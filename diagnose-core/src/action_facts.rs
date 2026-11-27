//! Bounds and checks hosts apply when they reconcile a conversation's
//! recorded device actions.

use crate::{action_result::ActionResultOrigin, session::PersistedAgentSession};

/// The most action rows a reconciliation reads for one conversation.
pub const MAX_ACTION_FACTS: usize = 200;

/// An action recorded by a subagent belongs to this subagent session and to
/// no later input or control than the session's own.
pub fn validate_origin(
    session: &PersistedAgentSession,
    origin: &ActionResultOrigin,
) -> Result<(), &'static str> {
    origin.validate().map_err(|_| "invalid action origin")?;
    if session.agent_role.subagent().is_none() {
        return Err("action does not belong to a subagent");
    }
    let fence = &origin.turn_fence;
    if fence.conversation_id != session.conversation_id
        || fence.actor_id != session.actor_id
        || !session.admits_agent_device(&fence.device_id)
        || fence.input_revision > session.input_revision
        || fence.control_revision > session.control_revision
    {
        return Err("action origin belongs to another conversation");
    }
    Ok(())
}
