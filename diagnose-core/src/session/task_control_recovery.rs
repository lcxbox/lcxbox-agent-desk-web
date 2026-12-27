//! Recovery of calls the executor left without a result that no durable
//! action record answers. A task tool call (`read_task_output`, `stop_task`)
//! is never called again: a read's result is unavailable, and a stop reports
//! whether the original command task row the host read records a stop
//! intent. A scheduled turn's refused service call gets its refusal.

use super::PersistedAgentSession;
use crate::chat::{ChatRole, ToolCall};
use crate::model_content::ModelContent;
use crate::model_message_labels::ServerResultSource;
use desk_agent_protocol::AgentError;
use std::collections::BTreeSet;

/// The result of an interrupted `read_task_output` call.
pub const RECOVERED_READ_UNAVAILABLE: &str = "result unavailable: the turn was interrupted before this task output read was saved. Call command_read_output again if the output is still needed.";

/// The result of an interrupted `stop_task` call whose task records no stop.
pub const RECOVERED_STOP_NOT_RECORDED: &str = "not executed: the turn was interrupted before this stop was recorded; the task was not asked to stop. Call command_stop again if it should still stop.";

/// An unanswered task tool call. `stop_task_id` is the task a well-formed
/// `stop_task` call names; the host answers whether that task's own row
/// records a stop intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTaskControl {
    pub call_id: String,
    pub stop_task_id: Option<String>,
}

/// Whether `name` is a task tool recovery closes without calling it again.
pub fn is_task_control(name: &str) -> bool {
    matches!(
        name,
        crate::tool_names::COMMAND_READ_OUTPUT | crate::tool_names::COMMAND_STOP
    )
}

impl PersistedAgentSession {
    /// The issuing call of `call_id`: the latest assistant message carrying it.
    fn issued_call(&self, call_id: &str) -> Option<ToolCall> {
        self.conversation
            .iter()
            .rev()
            .filter(|message| message.role == ChatRole::Assistant)
            .flat_map(|message| &message.tool_calls)
            .find(|call| call.id == call_id)
            .map(|call| ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            })
    }

    /// The task tool calls still without a result.
    pub fn open_task_controls(&self) -> Vec<OpenTaskControl> {
        self.unclosed_tool_call_ids()
            .into_iter()
            .filter_map(|call_id| {
                let call = self.issued_call(&call_id)?;
                if !is_task_control(&call.name) {
                    return None;
                }
                let stop_task_id = (call.name == crate::tool_names::COMMAND_STOP)
                    .then(|| crate::wait_tools::parse_stop_task(&call).ok())
                    .flatten();
                Some(OpenTaskControl {
                    call_id,
                    stop_task_id,
                })
            })
            .collect()
    }

    /// Whether `call_id` is a `run_in_background` command this scheduled
    /// turn refuses before any authorization.
    pub fn refuses_service_call(&self, call_id: &str) -> bool {
        self.issued_call(call_id).is_some_and(|call| {
            crate::exec_tools::refuses_scheduled_service(self.trigger_origin, &call)
        })
    }

    /// Give an open call this scheduled turn refuses as a service the same
    /// refusal the turn writes. The host first proves the call has no
    /// preparation or dispatch record. Returns false for any other call.
    pub fn close_refused_service(&mut self, call_id: &str) -> Result<bool, AgentError> {
        if !self.refuses_service_call(call_id)
            || !self.unclosed_tool_call_ids().iter().any(|id| id == call_id)
        {
            return Ok(false);
        }
        let message_id = crate::native_ids::stable(
            crate::native_ids::Kind::Message,
            &(
                "refused-service-recovery",
                &self.conversation_id,
                &self.current_turn_id,
                self.lease_token,
                call_id,
            ),
        );
        self.insert_recovered_result(
            message_id,
            call_id,
            &ModelContent::constant(crate::exec_tools::SCHEDULED_SERVICE_REFUSED),
            ServerResultSource::ExecutionPlaceholder,
        )?;
        Ok(true)
    }

    fn insert_recovered_result(
        &mut self,
        message_id: String,
        call_id: &str,
        content: &ModelContent,
        source: ServerResultSource,
    ) -> Result<(), AgentError> {
        if self
            .conversation
            .iter()
            .any(|message| message.message_id == message_id)
        {
            return Err(crate::subagent::invalid("recovered result already exists"));
        }
        let parent = self
            .issuing_message_id(call_id)
            .and_then(|id| {
                self.conversation
                    .iter()
                    .find(|message| message.message_id == id)
            })
            .and_then(|message| message.data_envelope.clone());
        let mut message = crate::chat::ChatMessage::tool_result_from(
            message_id,
            call_id,
            content,
            parent.as_ref(),
            source,
        )?;
        message.turn_id = self.current_turn_id.clone();
        self.insert_call_result(message);
        Ok(())
    }

    /// Give every open task tool call its only result. `stopped` holds the
    /// tasks whose own rows record a stop intent. Returns the closed calls.
    pub fn close_task_controls(
        &mut self,
        stopped: &BTreeSet<String>,
    ) -> Result<Vec<String>, AgentError> {
        let mut closed = Vec::new();
        for open in self.open_task_controls() {
            let content = match &open.stop_task_id {
                Some(task) if stopped.contains(task) => {
                    ModelContent::server_text(crate::wait_tools::stop_requested_content(task))
                }
                Some(_) => ModelContent::constant(RECOVERED_STOP_NOT_RECORDED),
                None if self
                    .issued_call(&open.call_id)
                    .is_some_and(|call| call.name == crate::tool_names::COMMAND_STOP) =>
                {
                    ModelContent::constant(RECOVERED_STOP_NOT_RECORDED)
                }
                None => ModelContent::constant(RECOVERED_READ_UNAVAILABLE),
            };
            let message_id = crate::native_ids::stable(
                crate::native_ids::Kind::Message,
                &(
                    "task-control-recovery",
                    &self.conversation_id,
                    &self.current_turn_id,
                    self.lease_token,
                    &open.call_id,
                ),
            );
            self.insert_recovered_result(
                message_id,
                &open.call_id,
                &content,
                ServerResultSource::RecoverToolCall,
            )?;
            closed.push(open.call_id);
        }
        Ok(closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ToolCallRef};

    fn session(calls: &[(&str, &str, &str)]) -> PersistedAgentSession {
        let mut session = PersistedAgentSession::new(
            "conversation",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-04T00:00:00Z",
        );
        session.current_turn_id = Some("turn".into());
        let mut step = ChatMessage::agent_tool_calls_with_replay(
            "step",
            "",
            calls
                .iter()
                .map(|(id, name, arguments)| ToolCallRef {
                    id: (*id).into(),
                    name: (*name).into(),
                    arguments_json: (*arguments).into(),
                })
                .collect(),
            crate::replay::ReplayDisposition::legacy_unknown(),
        );
        step.turn_id = Some("turn".into());
        session.conversation.push(step);
        session
    }

    fn text<'a>(session: &'a PersistedAgentSession, call: &str) -> Vec<&'a str> {
        session
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some(call))
            .map(|message| message.text.as_str())
            .collect()
    }

    /// A kept result stays; an open read is unavailable; an open stop
    /// reports the stop intent of its own task, never another's; other
    /// calls are left to their own recovery.
    #[test]
    fn open_task_tools_close_by_kind_and_stop_intent() {
        let mut session = session(&[
            (
                "kept",
                crate::tool_names::COMMAND_READ_OUTPUT,
                r#"{"background_task_id":"ex_a"}"#,
            ),
            (
                "read",
                crate::tool_names::COMMAND_READ_OUTPUT,
                r#"{"background_task_id":"ex_a"}"#,
            ),
            (
                "stopped",
                crate::tool_names::COMMAND_STOP,
                r#"{"background_task_id":"ex_a"}"#,
            ),
            (
                "unrecorded",
                crate::tool_names::COMMAND_STOP,
                r#"{"background_task_id":"ex_b"}"#,
            ),
            (
                "malformed",
                crate::tool_names::COMMAND_STOP,
                r#"{"task":1}"#,
            ),
            ("command", "command_run", r#"{"command":"ls"}"#),
        ]);
        session
            .conversation
            .push(ChatMessage::tool_result("kept-result", "kept", "output"));
        let open = session.open_task_controls();
        assert_eq!(
            open.iter()
                .map(|open| (open.call_id.as_str(), open.stop_task_id.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("read", None),
                ("stopped", Some("ex_a")),
                ("unrecorded", Some("ex_b")),
                ("malformed", None),
            ]
        );
        let closed = session
            .close_task_controls(&BTreeSet::from(["ex_a".to_owned()]))
            .unwrap();
        assert_eq!(closed, ["read", "stopped", "unrecorded", "malformed"]);
        assert_eq!(text(&session, "kept"), ["output"]);
        assert_eq!(text(&session, "read"), [RECOVERED_READ_UNAVAILABLE]);
        assert_eq!(
            text(&session, "stopped"),
            [crate::wait_tools::stop_requested_content("ex_a").as_str()]
        );
        assert_eq!(text(&session, "unrecorded"), [RECOVERED_STOP_NOT_RECORDED]);
        assert_eq!(text(&session, "malformed"), [RECOVERED_STOP_NOT_RECORDED]);
        assert_eq!(session.unclosed_tool_call_ids(), ["command"]);
        // A second recovery finds nothing left to close.
        assert!(session.open_task_controls().is_empty());
    }

    /// Only an open background command of a scheduled turn gets the refusal;
    /// a foreground command, an ordinary turn's service or a closed call
    /// stays for its own recovery.
    #[test]
    fn only_an_open_scheduled_service_call_gets_the_refusal() {
        const SERVICE: &str = r#"{"command":"npm run dev","run_in_background":true}"#;
        let mut session = session(&[
            ("service", "command_run", SERVICE),
            ("foreground", "command_run", r#"{"command":"ls"}"#),
        ]);
        assert!(!session.close_refused_service("service").unwrap());
        for origin in [
            crate::session::TriggerOrigin::ScheduledTask,
            crate::session::TriggerOrigin::ScheduledContinuation,
        ] {
            let mut scheduled = session.clone();
            scheduled.trigger_origin = origin;
            assert!(!scheduled.close_refused_service("foreground").unwrap());
            assert!(scheduled.close_refused_service("service").unwrap());
            assert_eq!(
                text(&scheduled, "service"),
                [crate::exec_tools::SCHEDULED_SERVICE_REFUSED]
            );
            assert!(!scheduled.close_refused_service("service").unwrap());
            assert_eq!(scheduled.unclosed_tool_call_ids(), ["foreground"]);
        }
        session.trigger_origin = crate::session::TriggerOrigin::ScheduledTask;
        assert!(session.refuses_service_call("service"));
    }
}
