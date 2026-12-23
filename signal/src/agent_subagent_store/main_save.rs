//! Save a main conversation that works under a delegation source: background
//! events that arrived during the turn are rebased in, and the visible
//! history is saved with the session in one transaction.
use super::*;
use crate::config::connection::DatabaseTransaction;

use desk_diagnose_core::subagent::seen::SeenTask;

#[cfg(test)]
pub(crate) async fn save_main_delegation_session(
    db: &DatabaseConnection,
    held: &mut PersistedAgentSession,
    seen: &[SeenTask],
) -> Result<(), DbErr> {
    save_main_delegation_session_with_event(db, held, seen, None).await
}

pub(crate) async fn save_main_delegation_session_with_event(
    db: &DatabaseConnection,
    held: &mut PersistedAgentSession,
    seen: &[SeenTask],
    task_status_event: Option<&desk_diagnose_core::dynamic_run::TaskStatusUpdatedEvent>,
) -> Result<(), DbErr> {
    let txn = desk_diagnose_core::future::boxed(|| async {
        crate::db::begin_write(db, session_row::Entity).await
    })
    .await?;
    let (parent_row, current) = desk_diagnose_core::future::boxed(|| async {
        parent_row_on(&txn, &held.conversation_id, &held.actor_id, &held.device_id).await
    })
    .await?;
    txn.mark_phase("parent_read");
    if !desk_diagnose_core::future::boxed(|| async {
        crate::goal_work::rebase_background_events_on(&txn, &current, held).await
    })
    .await?
        || (current.agent_data.is_some() && held.agent_data.is_none())
        || current.lease_token != held.lease_token
        || current.input_revision != held.input_revision
        || current.control_revision != held.control_revision
        || current.current_turn_id != held.current_turn_id
        || current.delegation_group_id != held.delegation_group_id
    {
        return Err(invalid());
    }
    let now = desk_agent_data_store::datetime::utc_now();
    desk_agent_data_store::owner_question::publish_on(&txn, held).await?;
    let version = if held.surface == desk_diagnose_core::session::AgentSessionSurface::AiAgent
        && held.agent_data.is_some()
    {
        desk_diagnose_core::future::send_phase(|| {
            save_main_history_on(
                &txn,
                held,
                now,
                seen,
                task_status_event,
                Some((parent_row, current)),
            )
        })
        .await?
    } else {
        drop(parent_row);
        drop(current);
        let version = desk_diagnose_core::future::boxed(|| async {
            super::session::write_child_session_on(&txn, held, now).await
        })
        .await?;
        consume_seen_on(&txn, held, seen, now.timestamp_millis()).await?;
        if let Some(update) = task_status_event {
            crate::agent_session_store::insert_task_status_event_on(&txn, held, update)
                .await
                .map_err(|error| DbErr::Custom(error.message))?;
        }
        version
    };
    desk_diagnose_core::future::boxed(|| desk_agent_data_store::snapshot_input::close(&txn, held))
        .await?;
    desk_diagnose_core::future::boxed(|| async { txn.commit().await }).await?;
    held.version = version;
    Ok(())
}

async fn consume_seen_on(
    txn: &DatabaseTransaction,
    held: &PersistedAgentSession,
    seen: &[SeenTask],
    now_ms: i64,
) -> Result<(), DbErr> {
    if !seen.is_empty() {
        desk_diagnose_core::future::send_phase(|| {
            desk_agent_data_store::subagent_store::consume_seen_on(txn, held, seen, now_ms)
        })
        .await
        .map_err(store_error)?;
    }
    Ok(())
}

async fn save_main_history_on(
    txn: &DatabaseTransaction,
    held: &PersistedAgentSession,
    now: sea_orm::prelude::DateTimeUtc,
    seen: &[SeenTask],
    task_status_event: Option<&desk_diagnose_core::dynamic_run::TaskStatusUpdatedEvent>,
    known_parent: Option<(Box<session_row::Model>, Box<PersistedAgentSession>)>,
) -> Result<i64, DbErr> {
    use super::super::{agent_data_store, agent_session_store::history_save};
    use desk_agent_protocol::ai_agent::history::HistoryAdmission;

    let mut prepared = desk_diagnose_core::future::send_phase(|| {
        agent_data_store::prepare_visible_history_reusing_on(txn, held, known_parent)
    })
    .await
    .map_err(history_error)?;
    txn.mark_phase("history_prepared");
    desk_diagnose_core::future::send_phase(|| prepared.observe_native_status_on(txn))
        .await
        .map_err(history_error)?;
    txn.mark_phase("native_status_observed");
    let captures = prepared.captures();
    let requests = prepared.requests(&captures).map_err(history_error)?;
    let deadlines = prepared.deadlines().map_err(history_error)?;
    let pending = desk_diagnose_core::future::send_phase(|| {
        agent_data_store::history::staged::prepare_requests_on(txn, &requests, &prepared.policy)
    })
    .await
    .map_err(history_error)?;

    txn.mark_phase("history_requests_prepared");
    let held_until = desk_diagnose_core::future::send_phase(|| prepared.finish_preparation_on(txn))
        .await
        .map_err(history_error)?;
    txn.mark_phase("preparation_finished");
    let version = held.version.checked_add(1).ok_or_else(|| invalid())?;
    let state_json = {
        let mut stored = Box::new(held.clone());
        desk_diagnose_core::image_input::retain_latest_session_image(&mut stored.conversation)
            .map_err(|_| invalid())?;
        desk_diagnose_core::image_input::strip_session_images(&mut stored.conversation);
        stored.version = version;
        stored.encode_json_for_storage().map_err(|_| invalid())?
    };
    txn.mark_phase("state_encoded");
    let deadline = held.turn_state.is_active().then_some(
        now + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
            90,
        )),
    );
    let changed = history_save::persist_on(
        txn,
        held,
        &state_json,
        version,
        now,
        deadline,
        Some(prepared.original.as_ref()),
    )
    .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }

    txn.mark_phase("session_persisted");
    consume_seen_on(txn, held, seen, now.timestamp_millis()).await?;
    if let Some(update) = task_status_event {
        crate::agent_session_store::insert_task_status_event_on(txn, held, update)
            .await
            .map_err(|error| DbErr::Custom(error.message))?;
    }
    // Citations are optional display metadata in their own savepoint; a
    // failure never discards the answer.
    if desk_diagnose_core::future::boxed(|| prepared.write_citations_on(txn))
        .await
        .is_err()
    {
        log::warn!("agent answer retained without an optional citation projection");
    }
    let outcomes = desk_diagnose_core::future::send_phase(|| pending.finalize_on())
        .await
        .map_err(history_error)?;
    txn.mark_phase("history_finalized");
    let completed =
        u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
    if outcomes.len() != deadlines.len()
        || held_until.is_some_and(|until| until <= completed)
        || outcomes.iter().zip(deadlines).any(|(outcome, deadline)| {
            matches!(
                outcome.admission,
                HistoryAdmission::Indexed | HistoryAdmission::Redacted
            ) && deadline.is_some_and(|until| until <= completed)
        })
    {
        return Err(invalid());
    }
    Ok(version)
}

fn history_error(error: super::super::agent_data_store::AgentStoreError) -> DbErr {
    match error {
        super::super::agent_data_store::AgentStoreError::Backend(error) => error,
        _ => invalid(),
    }
}
