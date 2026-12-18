//! Stop a subagent's current work, and delete a subagent. The owner's stop
//! with subagents and the owner's delete share the same stop.
use super::*;
use crate::config::connection::DatabaseTransaction;
use desk_agent_data_store::{entity::agent_subagent as subagent_row, subagent_store};
use sea_orm::Set;

/// Whether the subagent has anything a stop would end.
pub(super) async fn is_busy_on(
    txn: &DatabaseTransaction,
    row: &subagent_row::Model,
) -> Result<bool, DbErr> {
    let child = tools::child_session_on(txn, row).await?;
    Ok(has_current_work(&child)
        || subagent_store::unfinished_count_on(txn, &row.subagent_id)
            .await
            .map_err(store_error)?
            > 0)
}

fn has_current_work(child: &PersistedAgentSession) -> bool {
    child.turn_state.is_active()
        || child.subagent_wait.is_some()
        || child.terminal_permission_request_id.is_some()
        || child.decision_pause.is_some()
        || !child.pending_auto_triggers.is_empty()
}

/// Stop the subagent's turn and its device actions, cancel its unfinished
/// tasks and void its unread input. Returns the request ids to cancel and any
/// wait ends closed from awaiting permission.
pub(super) async fn stop_subagent_on(
    txn: &DatabaseTransaction,
    row: &subagent_row::Model,
    by: TaskActor,
    key: &str,
    now: sea_orm::prelude::DateTimeUtc,
    services: native_cancel::Services,
) -> Result<
    (
        Vec<String>,
        desk_diagnose_core::model_observability::permission::PendingWaitEnds,
    ),
    DbErr,
> {
    let now_ms = now.timestamp_millis();
    let stored = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(&row.child_conversation_id))
        .filter(session_row::Column::ActorId.eq(&row.actor_id))
        .filter(session_row::Column::DeviceId.eq(&row.device_id))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let child = PersistedAgentSession::decode_json(&stored.state_json).map_err(|_| invalid())?;
    let cancel_request_ids = child.current_request_id.iter().cloned().collect();
    native_cancel::cancel_native_actions_on(txn, &child, key, now_ms, services).await?;
    let mut wait_ends =
        desk_diagnose_core::model_observability::permission::PendingWaitEnds::default();
    if has_current_work(&child) {
        let mut stopped = child.clone();
        let pre_stop_wait =
            desk_diagnose_core::model_observability::permission::PendingWaitEnds::snapshot_from_markers(
                &stopped,
            );
        let closed_awaiting = desk_diagnose_core::session::stop::stop_subagent_session(
            &mut stopped,
            &now.to_rfc3339(),
        )
        .map_err(|_| invalid())?;
        wait_ends = pre_stop_wait.retain_closed(&closed_awaiting);
        crate::decision_resume::withdraw_on(txn, &child, &stopped).await?;
        stopped.version = stored.version.checked_add(1).ok_or_else(invalid)?;
        let projection = crate::agent_session_store::AgentSessionProjection::from_session(&stopped);
        let changed = crate::agent_session_store::apply_projection_to_update(
            session_row::Entity::update_many()
                .set(session_row::ActiveModel {
                    state_json: Set(stopped.encode_json_for_storage().map_err(|_| invalid())?),
                    version: Set(stopped.version),
                    lease_token: Set(i64::try_from(stopped.lease_token).map_err(|_| invalid())?),
                    lease_deadline: Set(None),
                    updated_at: Set(now),
                    ..Default::default()
                })
                .filter(session_row::Column::Id.eq(stored.id))
                .filter(session_row::Column::Version.eq(stored.version)),
            &projection,
        )
        .exec(txn)
        .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
    }
    subagent_store::cancel_unfinished_on(txn, row, None, by, now_ms)
        .await
        .map_err(store_error)?;
    subagent_store::void_pending_input_on(txn, &row.subagent_id, now_ms)
        .await
        .map_err(store_error)?;
    Ok((cancel_request_ids, wait_ends))
}

/// Delete the subagent after stopping its work; the main agent is told.
pub(super) async fn delete_subagent_on(
    txn: &DatabaseTransaction,
    row: &subagent_row::Model,
    now_ms: i64,
) -> Result<desk_diagnose_core::model_observability::permission::PendingWaitEnds, DbErr> {
    let now = sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now_ms).ok_or_else(invalid)?;
    let (_, wait_ends) = stop_subagent_on(
        txn,
        row,
        TaskActor::Owner,
        &format!("delete:{}", row.subagent_id),
        now,
        native_cancel::Services::Stop,
    )
    .await?;
    let current = subagent_store::find_on(
        txn,
        &row.root_conversation_id,
        &row.actor_id,
        &row.subagent_id,
    )
    .await
    .map_err(store_error)?;
    subagent_store::delete_on(txn, &current, now_ms)
        .await
        .map_err(store_error)?;
    Ok(wait_ends)
}
