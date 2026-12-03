//! Bounded interpretation of the output of one owner-confirmed exact command.

use desk_agent_protocol::{AgentError, AgentErrorKind, data_lineage::DestinationIdentity};
use serde::{Deserialize, Serialize};

use crate::{chat::ChatRole, seam::ModelRequest, session::PersistedAgentSession};

pub const COMPLETION_GRACE_MS: u64 = 5 * 60 * 1000;

pub const INTERPRETATION_INSTRUCTION: &str = "\n\nThis is a completed-command result interpretation, not an action turn. No tools are available. Summarize only the supplied result in the conversation language and say nothing about other parts of the task. A receipt is not proof of success: inspect started, failure, exit_code, termination_signal and diagnostics together with retained output. Missing exit status or cleanup failure after startup means the final effects may be unknown; do not claim nothing happened or recommend automatic retry. Native OS refusal is distinct from owner approval. Do not emit tool invocation markup, tool-call JSON, or claim to start further operations. If more investigation is needed, say that it has not been performed, without describing how this turn was started or what it can access.";

/// Detect invocation structures, not a casual reference to a protocol name.
/// These bytes are never parsed into executable operations.
pub fn contains_tool_invocation(text: &str) -> bool {
    let mut fenced = false;
    let visible = text
        .lines()
        .filter(|line| {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                return false;
            }
            !fenced && !line.trim_start().starts_with('>')
        })
        .collect::<Vec<_>>()
        .join("\n");
    (visible.contains("<｜｜DSML｜｜tool_calls>") && visible.contains("<｜｜DSML｜｜invoke name="))
        || (visible.contains("<tool_calls>") && visible.contains("<invoke name="))
        || serde_json::from_str::<serde_json::Value>(visible.trim())
            .ok()
            .is_some_and(|value| {
                value
                    .get("tool_calls")
                    .and_then(|calls| calls.as_array())
                    .is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.pointer("/function/name")
                                .and_then(|name| name.as_str())
                                .is_some()
                        })
                    })
            })
}

pub fn invalid_interpretation_error() -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: "The command result is saved, but the model returned an invalid tool invocation instead of interpreting it. No additional command was executed.".into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCompletionContext {
    pub destination: DestinationIdentity,
    pub captured_at_unix_ms: u64,
    /// End of the interpretation window. `None` for a background command
    /// that has not settled yet: its window opens at its first durable
    /// terminal time ([`Self::open_notification_window`]).
    pub expires_at_unix_ms: Option<u64>,
    pub context: Box<CommandSessionContext>,
}

/// Session context a command result was admitted under. Compared by value; an
/// attachment turning stale, a policy change or a scope change prevents reuse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSessionContext {
    pub attachments: Vec<(String, crate::context_attachment::AttachmentState)>,
    pub policy_revision: i64,
    pub scope: desk_agent_protocol::AgentScope,
}

pub fn session_context(session: &PersistedAgentSession) -> Box<CommandSessionContext> {
    Box::new(CommandSessionContext {
        attachments: session
            .context_attachments
            .iter()
            .map(|attachment| (attachment.attachment_id.clone(), attachment.state.clone()))
            .collect(),
        policy_revision: session.policy_revision,
        scope: session.scope_snapshot.clone(),
    })
}

impl CommandCompletionContext {
    pub fn capture(
        session: &PersistedAgentSession,
        destination: DestinationIdentity,
        now: u64,
        approved_runtime_ms: u32,
    ) -> Result<Self, AgentError> {
        if now == 0 || approved_runtime_ms == 0 {
            return Err(denied());
        }
        let window_end = now
            .checked_add(u64::from(approved_runtime_ms))
            .and_then(|deadline| deadline.checked_add(COMPLETION_GRACE_MS))
            .ok_or_else(denied)?;
        let mut context = Self::capture_background(session, destination, now)?;
        context.expires_at_unix_ms = Some(context.bounded_by_scope(window_end)?);
        context.validate()?;
        Ok(context)
    }

    /// Freeze the device, recipient and session context of a background
    /// command at dispatch. It runs without a time limit, so no window is set
    /// until it settles.
    pub fn capture_background(
        session: &PersistedAgentSession,
        destination: DestinationIdentity,
        now: u64,
    ) -> Result<Self, AgentError> {
        let context = Self {
            destination,
            captured_at_unix_ms: now,
            expires_at_unix_ms: None,
            context: session_context(session),
        };
        context.validate()?;
        Ok(context)
    }

    /// Open the exit-notification window of a background command at its first
    /// durable terminal time: grace after it, still bounded by the scope
    /// expiry frozen at dispatch. Opening it again keeps the first window.
    pub fn open_notification_window(&mut self, terminal_at_unix_ms: u64) -> Result<(), AgentError> {
        if self.expires_at_unix_ms.is_some() {
            return Ok(());
        }
        let window_end = terminal_at_unix_ms
            .max(self.captured_at_unix_ms)
            .checked_add(COMPLETION_GRACE_MS)
            .ok_or_else(denied)?;
        let expires = self.bounded_by_scope(window_end)?;
        if expires <= self.captured_at_unix_ms {
            return Err(denied());
        }
        self.expires_at_unix_ms = Some(expires);
        Ok(())
    }

    fn bounded_by_scope(&self, window_end: u64) -> Result<u64, AgentError> {
        let Some(scope_expiry) = &self.context.scope.expires_at else {
            return Ok(window_end);
        };
        let expiry = desk_utils::datetime::parse_rfc3339(scope_expiry).map_err(|_| denied())?;
        Ok(window_end
            .min(u64::try_from(desk_utils::datetime::unix_millis(expiry)).map_err(|_| denied())?))
    }

    pub fn validate(&self) -> Result<(), AgentError> {
        self.destination.validate().map_err(|_| denied())?;
        if !matches!(self.destination, DestinationIdentity::Model { .. })
            || self.captured_at_unix_ms == 0
            || self
                .expires_at_unix_ms
                .is_some_and(|expires| expires <= self.captured_at_unix_ms)
        {
            return Err(denied());
        }
        Ok(())
    }

    pub fn check(
        &self,
        session: &PersistedAgentSession,
        destination: &DestinationIdentity,
        now: u64,
    ) -> Result<(), AgentError> {
        self.validate()?;
        // An unsettled background command has no window to interpret in.
        let Some(expires) = self.expires_at_unix_ms else {
            return Err(denied());
        };
        if !crate::model_egress::same_recipient(&self.destination, destination)
            || now < self.captured_at_unix_ms
            || now >= expires
            || self.context != session_context(session)
        {
            return Err(denied());
        }
        Ok(())
    }
}

/// The caller must first validate the immutable receipt and its pending trigger.
/// Old tool-call groups and observations are not inputs to result interpretation.
pub fn project_request(
    mut request: ModelRequest,
    session: &PersistedAgentSession,
    event_id: &str,
) -> Result<ModelRequest, AgentError> {
    if !request.tools.is_empty() {
        return Err(denied());
    }
    let result = session
        .conversation
        .iter()
        .find(|message| message.message_id == event_id)
        .filter(|message| {
            matches!(message.role, ChatRole::Tool | ChatRole::UntrustedOutput)
                && message.data_envelope.is_some()
        })
        .ok_or_else(denied)?;
    let requirement = crate::permission_resume::latest_user_requirement(&session.conversation)
        .filter(|message| message.data_envelope.is_some())
        .ok_or_else(denied)?;
    let runtime = request
        .messages
        .iter()
        .filter(|message| crate::runtime_context::is_runtime(message))
        .cloned()
        .collect::<Vec<_>>();
    request
        .messages
        .retain(|message| message.role == ChatRole::System);
    request.messages.push(requirement.clone());
    let mut projected_result = result.clone();
    projected_result.role = ChatRole::UntrustedOutput;
    request.messages.push(projected_result);
    request.messages.extend(runtime);
    Ok(request)
}

fn denied() -> AgentError {
    AgentError { kind: AgentErrorKind::PermissionDenied,
        message: "The completed result is saved, but its original model export authorization is no longer available.".into(),
        retryable: false, safe_for_model: true, error_code: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat::ChatMessage, prompt::ResponseFormatSpec};

    #[test]
    fn detects_invocations_without_treating_protocol_discussion_as_execution() {
        let markup = "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"exec\">";
        assert!(contains_tool_invocation(markup));
        assert!(contains_tool_invocation(
            r#"{"tool_calls":[{"function":{"name":"exec","arguments":"{}"}}]}"#
        ));
        assert!(!contains_tool_invocation(
            "The DSML tool_calls marker is malformed."
        ));
        assert!(!contains_tool_invocation(&format!(
            "Example:\n```xml\n{markup}\n```"
        )));
        assert!(!contains_tool_invocation(
            "780G is used. Further investigation has not been performed."
        ));
    }

    fn destination() -> DestinationIdentity {
        DestinationIdentity::Model {
            connection_id: "provider".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        }
    }
    fn session() -> PersistedAgentSession {
        PersistedAgentSession::new(
            "run",
            "owner",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "now",
        )
    }

    #[test]
    fn approved_runtime_plus_grace_survives_five_minutes_but_is_bounded_and_pinned() {
        let original = session();
        let now = 1000;
        let frozen =
            CommandCompletionContext::capture(&original, destination(), now, 600_000).unwrap();
        assert_eq!(frozen.expires_at_unix_ms, Some(901_000));
        frozen
            .check(&original, &destination(), now + 320_000)
            .unwrap();
        frozen.check(&original, &destination(), 900_999).unwrap();
        assert!(frozen.check(&original, &destination(), 901_000).is_err());
        assert!(frozen.check(&original, &destination(), now - 1).is_err());
        // Another model or connection of the gateway family completes it;
        // another family does not.
        let mut changed = destination();
        if let DestinationIdentity::Model {
            model_id,
            connection_revision,
            ..
        } = &mut changed
        {
            *model_id = "other".into();
            *connection_revision += 1;
        }
        frozen.check(&original, &changed, now + 320_000).unwrap();
        if let DestinationIdentity::Model { connection_id, .. } = &mut changed {
            *connection_id = "approval:1".into();
        }
        assert!(frozen.check(&original, &changed, now + 320_000).is_err());
        let mut changed = original.clone();
        changed.policy_revision += 1;
        assert!(
            frozen
                .check(&changed, &destination(), now + 320_000)
                .is_err()
        );
        let encoded = serde_json::to_string(&frozen).unwrap();
        assert_eq!(
            serde_json::from_str::<CommandCompletionContext>(&encoded).unwrap(),
            frozen
        );
        let mut changed = original.clone();
        changed.scope_snapshot.policy_name = Some("another-policy".into());
        assert!(
            frozen
                .check(&changed, &destination(), now + 320_000)
                .is_err()
        );
        // An attachment that later turns stale invalidates the captured context.
        let mut attached = original.clone();
        attached
            .context_attachments
            .push(crate::context_attachment::tests::attachment(
                "attachment",
                "request",
            ));
        let pinned =
            CommandCompletionContext::capture(&attached, destination(), now, 600_000).unwrap();
        pinned.check(&attached, &destination(), now + 1).unwrap();
        attached.context_attachments[0]
            .mark_stale(crate::context_attachment::AttachmentStaleReason::Expired);
        assert!(pinned.check(&attached, &destination(), now + 1).is_err());
        assert!(CommandCompletionContext::capture(&original, destination(), now, 0).is_err());
        assert!(CommandCompletionContext::capture(&original, destination(), u64::MAX, 1).is_err());
        let mut scoped = original;
        scoped.scope_snapshot.expires_at = Some("1970-01-01T00:07:00Z".into());
        let limited =
            CommandCompletionContext::capture(&scoped, destination(), now, 600_000).unwrap();
        assert_eq!(limited.expires_at_unix_ms, Some(420_000));
        assert!(limited.check(&scoped, &destination(), 420_000).is_err());
    }

    #[test]
    fn a_background_command_opens_its_window_at_its_first_terminal_time() {
        let original = session();
        let dispatched_at = 1000;
        let mut frozen =
            CommandCompletionContext::capture_background(&original, destination(), dispatched_at)
                .unwrap();
        assert_eq!(frozen.expires_at_unix_ms, None);
        // Not interpretable before it settles, however long it runs.
        assert!(frozen.check(&original, &destination(), 2_000).is_err());
        let encoded = serde_json::to_string(&frozen).unwrap();
        assert_eq!(
            serde_json::from_str::<CommandCompletionContext>(&encoded).unwrap(),
            frozen
        );
        // Hours after dispatch, far past dispatch + default limit + grace.
        let terminal = dispatched_at + 6 * 3_600_000;
        frozen.open_notification_window(terminal).unwrap();
        assert_eq!(
            frozen.expires_at_unix_ms,
            Some(terminal + COMPLETION_GRACE_MS)
        );
        frozen
            .check(&original, &destination(), terminal + 1)
            .unwrap();
        assert!(
            frozen
                .check(&original, &destination(), terminal + COMPLETION_GRACE_MS)
                .is_err()
        );
        // A later terminal observation keeps the first window.
        frozen.open_notification_window(terminal + 60_000).unwrap();
        assert_eq!(
            frozen.expires_at_unix_ms,
            Some(terminal + COMPLETION_GRACE_MS)
        );
        // The session context frozen at dispatch still applies.
        let mut changed = original.clone();
        changed.policy_revision += 1;
        assert!(
            frozen
                .check(&changed, &destination(), terminal + 1)
                .is_err()
        );
        // The scope expiry frozen at dispatch bounds the window.
        let mut scoped = original;
        scoped.scope_snapshot.expires_at = Some("1970-01-01T00:07:00Z".into());
        let mut limited =
            CommandCompletionContext::capture_background(&scoped, destination(), dispatched_at)
                .unwrap();
        limited.open_notification_window(400_000).unwrap();
        assert_eq!(limited.expires_at_unix_ms, Some(420_000));
        let mut expired =
            CommandCompletionContext::capture_background(&scoped, destination(), dispatched_at)
                .unwrap();
        expired.open_notification_window(500_000).unwrap();
        assert!(expired.check(&scoped, &destination(), 500_001).is_err());
    }

    #[test]
    fn projection_keeps_only_original_requirement_and_exact_result_without_renewing_labels() {
        let mut session = session();
        let user = crate::model_message_labels::model_bound_user_message(
            "user".into(),
            "Find large directories".into(),
            destination(),
        )
        .unwrap();
        let mut result = ChatMessage::text("event", ChatRole::UntrustedOutput, "du completed");
        result.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&result.text))
                .build(),
            user.data_envelope.as_ref(),
            "call",
            "exec_command",
            false,
        )
        .unwrap();
        result.tool_call_id = Some("call".into());
        session.conversation = vec![
            user.clone(),
            ChatMessage::text("old", ChatRole::Assistant, "expired old observation"),
            result.clone(),
        ];
        let request = ModelRequest::text_only(
            vec![ChatMessage::public_system("system", "trusted prompt")],
            ResponseFormatSpec::None,
        );
        let projected = project_request(request.clone(), &session, "event").unwrap();
        assert_eq!(projected.messages.len(), 3);
        assert_eq!(projected.messages[1], user);
        assert_eq!(projected.messages[2], result);
        assert!(projected.tools.is_empty());
        assert!(project_request(request.clone(), &session, "missing").is_err());
        session.conversation.last_mut().unwrap().data_envelope = None;
        assert!(project_request(request, &session, "event").is_err());
    }
}
