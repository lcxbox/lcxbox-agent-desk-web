//! Save a subagent's conversation under its own lease, like a main
//! conversation's.
use super::*;
use crate::config::connection::DatabaseTransaction;
use sea_orm::Set;

pub(crate) async fn save_child_session_with_event(
    db: &DatabaseConnection,
    session: &mut PersistedAgentSession,
    task_status_event: Option<&desk_diagnose_core::dynamic_run::TaskStatusUpdatedEvent>,
) -> Result<(), DbErr> {
    desk_diagnose_core::image_input::retain_latest_session_image(&mut session.conversation)
        .map_err(|_| invalid())?;
    let identity = session.agent_role.subagent().ok_or_else(|| invalid())?;
    let txn = desk_diagnose_core::future::boxed(|| async {
        crate::db::begin_write(db, session_row::Entity).await
    })
    .await?;
    let history = desk_diagnose_core::future::boxed(|| {
        crate::agent_data_store::native_scope_on(
            &txn,
            &session.actor_id,
            &session.device_id,
            &identity.root_conversation_id,
        )
    })
    .await?;
    let now = desk_agent_data_store::datetime::utc_now();
    let version = desk_diagnose_core::future::boxed(|| async {
        write_child_session_on(&txn, session, now).await
    })
    .await?;
    if let Some(update) = task_status_event {
        crate::agent_session_store::insert_task_status_event_on(&txn, session, update)
            .await
            .map_err(|error| DbErr::Custom(error.message))?;
    }
    if let Some(history) = &history {
        desk_diagnose_core::future::boxed(|| history.capture_on(&txn)).await?;
    }
    desk_diagnose_core::future::boxed(|| {
        desk_agent_data_store::snapshot_input::close(&txn, session)
    })
    .await?;
    desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
    session.version = version;
    Ok(())
}

/// Writes only the held version and lease. Receipt paths keep their own
/// reconciliation transaction and do not call this planning-state writer.
pub(crate) async fn write_child_session_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    now: sea_orm::prelude::DateTimeUtc,
) -> Result<i64, DbErr> {
    let version = session.version.checked_add(1).ok_or_else(|| invalid())?;
    let mut stored = session.clone();
    desk_diagnose_core::image_input::retain_latest_session_image(&mut stored.conversation)
        .map_err(|_| invalid())?;
    desk_diagnose_core::image_input::strip_session_images(&mut stored.conversation);
    stored.version = version;
    let deadline = session.turn_state.is_active().then_some(
        now + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
            90,
        )),
    );
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(&stored);
    let changed = crate::agent_session_store::apply_projection_to_update(
        session_row::Entity::update_many()
            .set(session_row::ActiveModel {
                state_json: Set(stored.encode_json_for_storage().map_err(|_| invalid())?),
                version: Set(version),
                lease_deadline: Set(deadline),
                updated_at: Set(now),

                ..Default::default()
            })
            .filter(session_row::Column::ConversationId.eq(&session.conversation_id))
            .filter(session_row::Column::ActorId.eq(&session.actor_id))
            .filter(session_row::Column::DeviceId.eq(&session.device_id))
            .filter(session_row::Column::Version.eq(session.version))
            .filter(
                session_row::Column::LeaseToken
                    .eq(i64::try_from(session.lease_token).map_err(|_| invalid())?),
            ),
        &projection,
    )
    .exec(txn)
    .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(version)
}
