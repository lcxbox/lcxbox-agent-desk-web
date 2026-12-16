//! Stop a conversation's current work while preserving execution identities
//! for immutable receipts. Closing a missing result says only that it is
//! unavailable.

use super::{PersistedAgentSession, TurnState};
use sha2::{Digest, Sha256};

/// The owner stopped the main conversation. It stays stopped until a new
/// owner input or an explicit goal resume.
pub fn stop_main_session(
    session: &mut PersistedAgentSession,
    now: &str,
) -> Result<Vec<String>, &'static str> {
    if !session.agent_role.is_main() || session.surface != super::AgentSessionSurface::AiAgent {
        return Err("main stop requires an owner agent session");
    }
    let mut next = session.clone();
    let closed_awaiting = stop_current_work(&mut next, now)?;
    next.main_stopped = true;
    next.stopped_at = Some(next.control_revision);
    next.main_coordination = None;
    next.coordinating_work = None;
    *session = next;
    Ok(closed_awaiting)
}

/// A stop that includes the subagents, or a deletion, ends the subagent's
/// current turn. The main agent's next message starts it again.
pub fn stop_subagent_session(
    session: &mut PersistedAgentSession,
    now: &str,
) -> Result<Vec<String>, &'static str> {
    if session.agent_role.subagent().is_none() {
        return Err("subagent stop requires a subagent session");
    }
    let mut next = session.clone();
    let closed_awaiting = stop_current_work(&mut next, now)?;
    *session = next;
    Ok(closed_awaiting)
}

fn stop_current_work(
    next: &mut PersistedAgentSession,
    now: &str,
) -> Result<Vec<String>, &'static str> {
    next.control_revision = next
        .control_revision
        .checked_add(1)
        .filter(|value| *value <= i64::MAX as u64)
        .ok_or("control revision exhausted")?;
    next.lease_token = next
        .lease_token
        .checked_add(1)
        .filter(|value| *value <= i64::MAX as u64)
        .ok_or("lease exhausted")?;
    let closed_awaiting = next
        .close_awaiting_permission("not executed: the owner stopped generation before approval")
        .map_err(|_| "paused permission call is missing")?;
    close_unclosed_calls(
        next,
        "tool result unavailable after the owner stopped generation; do not infer success, nonexecution, or permission to retry",
        crate::model_message_labels::ServerResultSource::OwnerStopResultUnavailable,
        "owner-stop",
    )?;
    crate::proposal_review::withdraw_pause(next);
    if next.has_admitted_personal_input() {
        for request in &mut next.permission_requests {
            if request.state.can_user_decide() {
                request.state = crate::dynamic_run::PermissionRequestState::Withdrawn;
            }
        }
    }
    next.subagent_wait = None;
    next.pending_auto_triggers.clear();
    next.pending_model_events.clear();
    next.finish_turn(TurnState::Cancelled, now);
    Ok(closed_awaiting)
}

/// Answer every call the conversation left open with an unavailable result,
/// keyed by the session's control revision so a replay writes the same ids.
fn close_unclosed_calls(
    next: &mut PersistedAgentSession,
    content: &'static str,
    source: crate::model_message_labels::ServerResultSource,
    id_prefix: &str,
) -> Result<(), &'static str> {
    // An accepted adjustment already follows the stopped owner's open calls.
    // Close those calls before the first unclaimed member, in tool-call order.
    let insert_at = next
        .steering
        .as_ref()
        .filter(|round| round.turn_id.is_none())
        .and_then(|round| round.members.first())
        .and_then(|first| {
            next.conversation.iter().position(|message| {
                message.role == crate::chat::ChatRole::User
                    && message.message_id == first.client_message_id
            })
        })
        .unwrap_or(next.conversation.len());
    for (position, call_id) in (insert_at..).zip(next.unclosed_tool_call_ids()) {
        let label = next
            .conversation
            .iter()
            .find(|message| {
                message.role == crate::chat::ChatRole::Assistant
                    && message.tool_calls.iter().any(|call| call.id == call_id)
            })
            .and_then(|message| message.data_envelope.as_ref())
            .cloned();
        let mut message = crate::chat::ChatMessage::tool_result_from(
            format!(
                "{id_prefix}-{:x}",
                Sha256::digest(
                    format!(
                        "{}:{}:{call_id}",
                        next.conversation_id, next.control_revision
                    )
                    .as_bytes()
                )
            ),
            &call_id,
            &crate::model_content::ModelContent::constant(content),
            label.as_ref(),
            source,
        )
        .map_err(|_| "invalid unavailable tool result label")?;
        message.turn_id = next.current_turn_id.clone();
        next.conversation.insert(position, message);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running(mut session: PersistedAgentSession) -> PersistedAgentSession {
        session.surface = super::super::AgentSessionSurface::AiAgent;
        session
            .begin_turn(
                "turn",
                None,
                None,
                1,
                session.scope_snapshot.clone(),
                "2026-11-26T00:00:00Z",
            )
            .unwrap();
        session
            .conversation
            .push(crate::chat::ChatMessage::agent_tool_calls(
                "call-message",
                "",
                vec![crate::chat::ToolCallRef {
                    id: "open-call".into(),
                    name: "read_system_info".into(),
                    arguments_json: "{}".into(),
                }],
            ));
        session
    }

    #[test]
    fn a_stop_closes_open_calls_before_the_unclaimed_adjustments() {
        use crate::chat::{ChatMessage, ChatRole};
        let mut main = running(PersistedAgentSession::subagent_for_test(
            "main",
            "owner",
            "device",
            "root",
            &[],
        ));
        main.agent_role = crate::subagent::AgentRole::Main;
        main.input_revision = 1;
        main.trigger_origin = super::super::TriggerOrigin::User;
        let target = main.steer_target().unwrap();
        for id in ["second", "third"] {
            main.accept_adjustment(&target, id, id).unwrap();
            main.conversation
                .push(ChatMessage::text(id, ChatRole::User, id));
            main.input_revision += 1;
        }
        stop_main_session(&mut main, "2026-11-26T00:00:01Z").unwrap();
        assert!(main.unclosed_tool_call_ids().is_empty());
        let tail = &main.conversation[main.conversation.len() - 3..];
        assert_eq!(tail[0].role, ChatRole::Tool);
        assert_eq!(tail[0].turn_id.as_deref(), Some("turn"));
        assert_eq!(tail[1].message_id, "second");
        assert_eq!(tail[2].message_id, "third");
        assert!(tail[1..].iter().all(|message| message.turn_id.is_none()));
    }

    #[test]
    fn a_stop_closes_open_calls_and_only_a_main_stop_persists() {
        let mut main = running(PersistedAgentSession::subagent_for_test(
            "main",
            "owner",
            "device",
            "root",
            &[],
        ));
        main.agent_role = crate::subagent::AgentRole::Main;
        stop_main_session(&mut main, "2026-11-26T00:00:01Z").unwrap();
        assert!(main.main_stopped);
        assert_eq!(main.turn_state, TurnState::Cancelled);
        assert!(main.unclosed_tool_call_ids().is_empty());
        let mut child = running(PersistedAgentSession::subagent_for_test(
            "child",
            "owner",
            "device",
            "root",
            &[],
        ));
        assert!(stop_main_session(&mut child.clone(), "now").is_err());
        stop_subagent_session(&mut child, "2026-11-26T00:00:01Z").unwrap();
        assert!(!child.main_stopped);
        assert_eq!(child.turn_state, TurnState::Cancelled);
        assert!(child.unclosed_tool_call_ids().is_empty());
        assert!(stop_subagent_session(&mut main, "now").is_err());
    }
}
