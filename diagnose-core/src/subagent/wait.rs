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
    SkillFork {
        task_ids: Vec<String>,
        explicit: bool,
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
            WaitTarget::Updates { task_ids } | WaitTarget::SkillFork { task_ids, .. }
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
            WaitTarget::SkillFork { task_ids, .. } => {
                task_id.is_some_and(|id| task_ids.iter().any(|t| t == id))
            }
            WaitTarget::Device { .. } => false,
        }
    }

    pub fn receipt_text(&self, status: WaitStatus) -> String {
        serde_json::json!({"wait_id": self.wait_id, "target": self.target, "status": status})
            .to_string()
    }
}

/// Public device reference a subagent is currently waiting for. Avoids
/// exposing raw numeric device ids when the target is no longer admitted.
pub fn waiting_device_ref(session: &PersistedAgentSession) -> Option<String> {
    let target_ref = match session.subagent_wait.as_ref().map(|wait| &wait.target) {
        Some(WaitTarget::Device { target_ref }) => target_ref,
        _ => return None,
    };
    if let Some(target) = session
        .admitted_agent_request_targets()
        .and_then(|targets| {
            targets
                .iter()
                .find(|target| target.reference == *target_ref || target.device_id == *target_ref)
        })
    {
        return Some(target.reference.clone());
    }
    (!target_ref.bytes().all(|byte| byte.is_ascii_digit())).then(|| target_ref.clone())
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
    if matches!(wait.target, WaitTarget::SkillFork { explicit: true, .. }) {
        // Explicit invocations have no assistant call or tool receipt. The
        // mailbox notification supplies their result to the resumed turn.
        return Ok(wait);
    }
    let covered = session.is_checkpoint_covered(&wait.result_message_id);
    let Some(index) = session.conversation.iter().position(|message| {
        message.message_id == wait.result_message_id
            && message.role == ChatRole::Tool
            && message.tool_call_id.as_deref() == Some(wait.tool_call_id.as_str())
    }) else {
        return Err(invalid("the wait receipt is unavailable"));
    };
    if session.conversation[index].text != wait.receipt_text(WaitStatus::Waiting) {
        return Err(invalid("the wait receipt changed"));
    }
    let label = session.conversation[index]
        .data_envelope
        .clone()
        .ok_or_else(|| invalid("the wait receipt is unlabelled"))?;
    let text = wait.receipt_text(status);
    let tool = match wait.target {
        WaitTarget::SkillFork { .. } => crate::tool_names::SKILL_LOAD,
        WaitTarget::Updates { .. } => crate::tool_names::SUBAGENT_WAIT,
        WaitTarget::Device { .. } => crate::tool_names::SUBAGENT_WAIT_DEVICE,
    };
    let resolved_id = format!("{}-resolved", wait.wait_id);
    let resolved =
        super::projection::envelope(&resolved_id, &text, tool, std::slice::from_ref(&label))?;
    if covered {
        session.record_pending_model_event(
            resolved_id.clone(),
            crate::session::PendingModelEventKind::SubagentWaitResolved,
        );
        let mut event = ChatMessage::system_event(&resolved_id, text);
        event.set_label(Some(resolved));
        session.conversation.push(event);
    } else {
        session.conversation[index].replace_content(text, Some(resolved));
        session.conversation[index].tool_status = Some(match status {
            WaitStatus::Ready => desk_agent_protocol::agent_event::ToolStatus::Completed,
            WaitStatus::Unavailable => desk_agent_protocol::agent_event::ToolStatus::Unavailable,
            WaitStatus::Waiting => unreachable!("a pending wait cannot be resolved as waiting"),
        });
    }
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
    message.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::Waiting);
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

    #[test]
    fn resolve_appends_event_when_waiting_receipt_is_checkpoint_covered() {
        use crate::model_context::{
            CONTEXT_SUMMARY_PROMPT_VERSION, CONTEXT_SUMMARY_SCHEMA_VERSION, CompressorProvenanceV1,
            ContextBuildPlan, PinnedContextPolicy, apply_validated_checkpoint,
            parse_validated_context_summary, plan_model_context,
        };
        use crate::model_profile::WireProtocol;
        use crate::replay::{ReplayDisposition, SourceContextKey};
        use desk_agent_protocol::data_lineage::DestinationIdentity;

        let scope = desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("root", "1", "", 1, scope, "2026-11-27T00:00:00Z");
        let source = SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "same",
            "model:1",
            "test",
        );
        let policy = PinnedContextPolicy::checkpoint_summary(
            source.clone(),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
            0,
        )
        .unwrap()
        .with_request_overhead_tokens(crate::MIN_MODEL_CONTEXT_TOKENS * 4)
        .unwrap();
        let dest = DestinationIdentity::Model {
            connection_id: "same".into(),
            connection_revision: 1,
            model_id: "model:1".into(),
            profile_revision: 1,
        };
        let issuing = crate::model_message_labels::model_bound_user_message(
            "m-user".into(),
            "x".repeat(17000 * 4),
            dest,
        )
        .unwrap();
        let issuing_env = issuing.data_envelope.clone().unwrap();
        let w = wait(WaitTarget::Updates { task_ids: vec![] });
        let mut call = ChatMessage::agent_tool_calls_with_replay(
            "m-call",
            "",
            vec![crate::chat::ToolCallRef {
                id: w.tool_call_id.clone(),
                name: crate::tool_names::SUBAGENT_WAIT.into(),
                arguments_json: "{}".into(),
            }],
            ReplayDisposition::NotRequired {
                source_context_key: source.clone(),
            },
        );
        call.set_label(Some(issuing_env.clone()));
        let receipt = pending_receipt(&w, crate::tool_names::SUBAGENT_WAIT, &issuing_env).unwrap();
        session.conversation = vec![issuing, call, receipt.clone()];
        session.subagent_wait = Some(w);

        let ContextBuildPlan::NeedsCompression(plan) = plan_model_context(
            &session.conversation,
            &session.model_context_state,
            &policy,
            1,
        )
        .unwrap() else {
            panic!("expected compression");
        };
        let raw = serde_json::json!({
            "goals": [{"text": "Wait for child", "source_message_ids": ["m-user"]}],
            "historical_constraints": [], "reported_observations": [],
            "completed_actions": [], "unresolved_questions": [], "next_steps": [],
            "important_identifiers": [], "omitted_evidence": []
        })
        .to_string();
        let validated = parse_validated_context_summary(
            &raw,
            &plan,
            CompressorProvenanceV1 {
                source_context_key: source.as_str().to_string(),
                connection_revision: 1,
                model_profile_revision: 1,
                prompt_version: CONTEXT_SUMMARY_PROMPT_VERSION.into(),
                schema_version: CONTEXT_SUMMARY_SCHEMA_VERSION,
                provider_call_key: "c".repeat(64),
                created_at: "2026-11-27T00:00:01Z".into(),
                created_turn_id: "turn-1".into(),
            },
        )
        .unwrap();
        let (state, _, _) = apply_validated_checkpoint(
            &plan,
            validated,
            &session.conversation,
            &session.model_context_state,
            1,
        )
        .unwrap();
        session.model_context_state = state;
        assert!(session.is_checkpoint_covered(&receipt.message_id));

        resolve(&mut session, WaitStatus::Ready).unwrap();
        assert_eq!(session.conversation[2], receipt);
        assert_eq!(session.conversation.len(), 4);
        assert_eq!(session.conversation[3].role, ChatRole::SystemEvent);
        assert!(session.conversation[3].text.contains("ready"));
        assert!(session.conversation[3].data_envelope.is_some());
        assert!(matches!(
            plan_model_context(
                &session.conversation,
                &session.model_context_state,
                &policy,
                2
            )
            .unwrap(),
            ContextBuildPlan::Ready(_)
        ));
    }

    #[test]
    fn waiting_device_ref_projects_admitted_reference_and_hides_unmatched_numeric_id() {
        let scope = desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        };
        let mut session =
            PersistedAgentSession::new("child", "1", "", 1, scope, "2026-11-27T00:00:00Z");
        session.surface = crate::session::AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        assert_eq!(waiting_device_ref(&session), None);

        session
            .bind_agent_input_targets(&[crate::dynamic_run::AgentInputTarget {
                reference: "dev-alpha".into(),
                device_id: "99999".into(),
                member_generation: Some(1),
            }])
            .unwrap();

        session.subagent_wait = Some(wait(WaitTarget::Device {
            target_ref: "99999".into(),
        }));
        assert_eq!(waiting_device_ref(&session).as_deref(), Some("dev-alpha"));

        session.subagent_wait = Some(wait(WaitTarget::Device {
            target_ref: "88888".into(),
        }));
        assert_eq!(waiting_device_ref(&session), None);

        session.subagent_wait = Some(wait(WaitTarget::Device {
            target_ref: "dev-beta".into(),
        }));
        assert_eq!(waiting_device_ref(&session).as_deref(), Some("dev-beta"));

        session.subagent_wait = None;
        assert_eq!(waiting_device_ref(&session), None);
    }
}
