//! A durable wait that ends the turn: the main agent waiting for subagent
//! updates, or a subagent waiting for one of its devices. The host resolves
//! it once, replacing the pending tool result before the turn resumes.

use serde::{Deserialize, Serialize};

use super::{invalid, valid_id};
use crate::{
    chat::{ChatMessage, ChatRole},
    session::PersistedAgentSession,
};
use desk_agent_protocol::AgentError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WaitTarget {
    /// Any update for the main conversation, or only for these tasks.
    Updates {
        task_ids: Vec<String>,
    },
    Device {
        target_ref: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubAgentWait {
    pub wait_id: String,
    pub tool_call_id: String,
    pub result_message_id: String,
    pub target: WaitTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    Waiting,
    Ready,
    /// The device left the subagent's devices, or the tasks no longer exist.
    Unavailable,
}

impl SubAgentWait {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_id(&self.wait_id)
            || !valid_id(&self.tool_call_id)
            || !valid_id(&self.result_message_id)
        {
            return Err("invalid subagent wait");
        }
        match &self.target {
            WaitTarget::Updates { task_ids }
                if task_ids.len() <= super::tools::MAX_WAIT_TASKS
                    && task_ids.iter().all(|id| valid_id(id)) =>
            {
                Ok(())
            }
            WaitTarget::Device { target_ref } if valid_id(target_ref) => Ok(()),
            _ => Err("invalid subagent wait"),
        }
    }

    /// Whether an update about `task_id` (none for a message) ends the wait.
    pub fn matches_update(&self, task_id: Option<&str>) -> bool {
        match &self.target {
            WaitTarget::Updates { task_ids } => {
                task_ids.is_empty() || task_id.is_none_or(|id| task_ids.iter().any(|t| t == id))
            }
            WaitTarget::Device { .. } => false,
        }
    }

    pub fn receipt_text(&self, status: WaitStatus) -> String {
        serde_json::json!({"wait_id": self.wait_id, "target": self.target, "status": status})
            .to_string()
    }
}

/// Replace the pending result of `wait` with its final status and clear the
/// wait, before the turn resumes. The host calls this in the same
/// transaction as the claim that resumes the turn.
pub fn resolve(
    session: &mut PersistedAgentSession,
    status: WaitStatus,
) -> Result<SubAgentWait, AgentError> {
    let wait = session
        .subagent_wait
        .take()
        .ok_or_else(|| invalid("no subagent wait is pending"))?;
    if status == WaitStatus::Waiting {
        return Err(invalid("a resolved wait needs a final status"));
    }
    let message = session
        .conversation
        .iter_mut()
        .find(|message| {
            message.message_id == wait.result_message_id
                && message.role == ChatRole::Tool
                && message.tool_call_id.as_deref() == Some(wait.tool_call_id.as_str())
        })
        .ok_or_else(|| invalid("the wait receipt is unavailable"))?;
    if message.text != wait.receipt_text(WaitStatus::Waiting) {
        return Err(invalid("the wait receipt changed"));
    }
    let label = message
        .data_envelope
        .clone()
        .ok_or_else(|| invalid("the wait receipt is unlabelled"))?;
    let text = wait.receipt_text(status);
    let tool = match wait.target {
        WaitTarget::Updates { .. } => super::tools::WAIT_UPDATES,
        WaitTarget::Device { .. } => super::tools::WAIT_DEVICE,
    };
    let resolved = super::projection::envelope(
        &format!("{}-resolved", wait.wait_id),
        &text,
        tool,
        std::slice::from_ref(&label),
    )?;
    message.replace_content(text, Some(resolved));
    Ok(wait)
}

/// The pending receipt a wait call returns, labelled from the issuing call.
pub fn pending_receipt(
    wait: &SubAgentWait,
    tool_name: &str,
    issuing: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> Result<ChatMessage, AgentError> {
    let text = wait.receipt_text(WaitStatus::Waiting);
    let mut message = ChatMessage::tool_result(&wait.result_message_id, &wait.tool_call_id, &text);
    message.tool_ok = Some(true);
    message.set_label(Some(super::projection::envelope(
        &wait.result_message_id,
        &text,
        tool_name,
        std::slice::from_ref(issuing),
    )?));
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(target: WaitTarget) -> SubAgentWait {
        SubAgentWait {
            wait_id: "wait".into(),
            tool_call_id: "call".into(),
            result_message_id: "result".into(),
            target,
        }
    }

    #[test]
    fn an_update_wait_matches_messages_and_its_tasks() {
        let any = wait(WaitTarget::Updates { task_ids: vec![] });
        assert!(any.matches_update(Some("t1")));
        assert!(any.matches_update(None));
        let some = wait(WaitTarget::Updates {
            task_ids: vec!["t1".into()],
        });
        assert!(some.matches_update(Some("t1")));
        assert!(!some.matches_update(Some("t2")));
        assert!(some.matches_update(None));
        let device = wait(WaitTarget::Device {
            target_ref: "d".into(),
        });
        assert!(!device.matches_update(None));
        assert!(device.validate().is_ok());
        assert!(
            wait(WaitTarget::Device {
                target_ref: " ".into()
            })
            .validate()
            .is_err()
        );
    }

    /// The wait tool commits the wait inside its running turn; that stored
    /// state reads back, and a main conversation cannot wait for a device.
    #[test]
    fn a_running_main_turn_stores_its_update_wait() {
        let scope = desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            mode: desk_agent_protocol::ExecutionMode::ReadOnly,
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("root", "1", "", 1, scope.clone(), "2026-11-27T00:00:00Z");
        session
            .begin_turn("turn", None, None, 1, scope, "2026-11-27T00:00:01Z")
            .unwrap();
        session.subagent_wait = Some(wait(WaitTarget::Updates { task_ids: vec![] }));
        let stored = session.encode_json_for_storage().unwrap();
        let restored = PersistedAgentSession::decode_json(&stored).unwrap();
        assert!(restored.turn_state.is_active());
        assert_eq!(restored.subagent_wait, session.subagent_wait);
        session.subagent_wait = Some(wait(WaitTarget::Device {
            target_ref: "d".into(),
        }));
        let stored = session.encode_json_for_storage().unwrap();
        assert!(PersistedAgentSession::decode_json(&stored).is_err());
    }
}
