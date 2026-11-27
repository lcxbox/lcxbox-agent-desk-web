//! Whether a subagent's actions may still use its main conversation's
//! approval mode.
use super::*;

pub(crate) async fn shared_approval_current_on<
    C: ConnectionTrait + crate::config::ConfigConnection,
>(
    db: &C,
    session: &PersistedAgentSession,
    _now_ms: i64,
) -> Result<bool, DbErr> {
    if !crate::agent_approval_store::review_mode_current_on(db, session).await? {
        return Ok(false);
    }
    let Some(identity) = session.agent_role.subagent() else {
        return Ok(true);
    };
    if !session.allows_delegated_review() || !check_child_action_on(db, session).await? {
        return Ok(false);
    }
    parent_on(
        db,
        &identity.root_conversation_id,
        &session.actor_id,
        &session.device_id,
    )
    .await?;
    Ok(!deleted_on(db, &identity.root_conversation_id).await?)
}
