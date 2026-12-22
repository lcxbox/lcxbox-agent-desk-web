//! Restore original results or proven undispatched calls in the scheduler transaction.
use super::*;
use crate::config::connection::DatabaseTransaction;
mod unknown;
use desk_diagnose_core::session::{ExecutionState, TriggerOrigin};
use sea_orm::{QueryOrder, QuerySelect};

fn invalid() -> DbErr {
    DbErr::Custom("invalid completed task recovery receipt".into())
}

pub(crate) async fn restore_completed_calls(
    txn: &DatabaseTransaction,
    session: &mut PersistedAgentSession,
    context: &crate::schedule_store::TaskReceiptContext,
    now: &str,
) -> Result<bool, DbErr> {
    if session.trigger_origin != TriggerOrigin::ScheduledTask
        || session.conversation_id != context.run_id()
    {
        return Err(invalid());
    }
    let rows = agent_action_item::Entity::find()
        .filter(agent_action_item::Column::ConversationId.eq(&session.conversation_id))
        .order_by_asc(agent_action_item::Column::Id)
        .limit(desk_diagnose_core::action_facts::MAX_ACTION_FACTS as u64 + 1)
        .lock_exclusive()
        .all(txn)
        .await?;
    if rows.len() > desk_diagnose_core::action_facts::MAX_ACTION_FACTS {
        return Err(invalid());
    }
    if rows.iter().any(|row| {
        !matches!(
            row.status.as_str(),
            CAPABILITY_WORK_SUCCEEDED
                | CAPABILITY_WORK_FAILED
                | CAPABILITY_WORK_PREPARED
                | CAPABILITY_WORK_SUPERSEDED
                | CAPABILITY_WORK_REVOKED
                | CAPABILITY_WORK_REVIEW_CLOSED
                | CAPABILITY_WORK_OUTCOME_UNKNOWN
                | CAPABILITY_WORK_DISPATCHING
        )
    }) {
        return Ok(false);
    }
    let mut next = session.clone_boxed();
    // Calls no action record answers: task tools never run again, and a
    // service this run refused before any authorization gets its refusal.
    crate::agent_exec_store::close_task_controls_on(txn, &mut next).await?;
    for call_id in next.unclosed_tool_call_ids() {
        if next.refuses_service_call(&call_id)
            && !rows.iter().any(|row| {
                row.tool_call_id == call_id
                    && session.current_turn_id.as_deref() == Some(row.turn_id.as_str())
            })
            && crate::entity::agent_exec_task::Entity::find()
                .filter(
                    crate::entity::agent_exec_task::Column::ConversationId
                        .eq(&session.conversation_id),
                )
                .filter(crate::entity::agent_exec_task::Column::ToolCallId.eq(&call_id))
                .one(txn)
                .await?
                .is_none()
            && !next
                .close_refused_service(&call_id)
                .map_err(|_| invalid())?
        {
            return Err(invalid());
        }
    }
    let now_ms = desk_utils::datetime::parse_rfc3339(now)
        .map(desk_utils::datetime::unix_millis)
        .ok()
        .and_then(|time| u64::try_from(time).ok())
        .ok_or_else(invalid)?;
    let mut handled_work = std::collections::BTreeSet::new();
    for row in &rows {
        if row.dispatch_intent_at.is_none() {
            continue;
        }
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(row.id))
            .one(txn)
            .await?
            .ok_or_else(invalid)?;
        let computer_original = desk_diagnose_core::future::send_phase(|| {
            super::computer_binding::original_on(txn, &outbox.dispatch_id)
        })
        .await?;
        let (outbox, work, payload) = computer_original.as_ref();
        if payload.command_origin.is_some() {
            desk_diagnose_core::future::send_phase(|| {
                super::scheduled_recovery::command::reconcile_history_on(
                    txn, &mut next, outbox, work, payload, now_ms, context,
                )
            })
            .await?;
            handled_work.insert(row.id);
        } else if work.result_schema_version == Some(1)
            && decode_prepared_payload(work)?.proposal.is_some()
        {
            SignalCapabilityGrantStore::validate_task_dispatch_history_on(
                txn,
                &outbox.dispatch_id,
                context.provenance(),
            )
            .await?;
            if super::scheduled_recovery::terminal::close(&mut next, outbox, work, payload)?
                .is_some()
            {
                handled_work.insert(row.id);
            }
        }
    }
    if rows
        .iter()
        .any(|row| row.status == CAPABILITY_WORK_DISPATCHING && !handled_work.contains(&row.id))
    {
        return Ok(false);
    }
    for row in &rows {
        if !matches!(
            row.status.as_str(),
            CAPABILITY_WORK_PREPARED
                | CAPABILITY_WORK_SUPERSEDED
                | CAPABILITY_WORK_REVOKED
                | CAPABILITY_WORK_REVIEW_CLOSED
        ) {
            continue;
        }
        if row.actor_id != session.actor_id
            || !crate::capability_grant_store::computer_binding::admits_work(session, row)?
            || session.current_turn_id.as_deref() != Some(row.turn_id.as_str())
        {
            return Err(invalid());
        }
        let payload = decode_prepared_payload(row)?;
        let grant_row = agent_capability_grant::Entity::find()
            .filter(agent_capability_grant::Column::GrantId.eq(payload.require_grant()?))
            .one(txn)
            .await?
            .ok_or_else(invalid)?;
        let grant = decode_grant(&grant_row)?;
        if !matches!(&grant.issued_by,
            desk_agent_protocol::capability_grant::CapabilityGrantIssuer::ScheduledRun { task, .. }
                if task == context.provenance())
        {
            return Err(invalid());
        }
        desk_diagnose_core::future::send_phase(|| {
            super::scheduled_recovery::prepared::close_on(txn, &mut next, row, now_ms)
        })
        .await?;
    }
    for row in &rows {
        if row.status == CAPABILITY_WORK_OUTCOME_UNKNOWN && !handled_work.contains(&row.id) {
            desk_diagnose_core::future::send_phase(|| {
                unknown::restore(txn, &mut next, row, context)
            })
            .await?;
        }
    }
    if !desk_diagnose_core::future::send_phase(|| {
        restore_computer_results_on(txn, session, &mut next, &rows, &handled_work, context, now)
    })
    .await?
    {
        return Ok(false);
    }
    *session = *next;
    Ok(true)
}

async fn restore_computer_results_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    next: &mut PersistedAgentSession,
    rows: &[agent_action_item::Model],
    handled_work: &std::collections::BTreeSet<i64>,
    context: &crate::schedule_store::TaskReceiptContext,
    now: &str,
) -> Result<bool, DbErr> {
    let mut calls = next.unclosed_tool_call_ids();
    for action in session
        .execution_state
        .tasks()
        .into_iter()
        .filter(|action| {
            action.kind != desk_diagnose_core::session::WorkKind::AgentExec
                && !rows.iter().any(|row| {
                    row.id == action.work_id && row.status == CAPABILITY_WORK_OUTCOME_UNKNOWN
                })
        })
    {
        let row = rows
            .iter()
            .find(|row| row.id == action.work_id)
            .ok_or_else(invalid)?;
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(row.id))
            .one(txn)
            .await?
            .ok_or_else(invalid)?;
        let computer_original = desk_diagnose_core::future::send_phase(|| {
            super::computer_binding::original_on(txn, &outbox.dispatch_id)
        })
        .await?;
        let (outbox, work, payload) = computer_original.as_ref();
        let original_action = desk_diagnose_core::session::ActionIdentity::new(
            work.id,
            &payload.call_id,
            &payload.dispatch_id,
            desk_diagnose_core::session::WorkKind::ComputerAction,
        );
        if *action != original_action {
            return Err(invalid());
        }
        if outbox.computer_binding_json.is_none() {
            return Ok(false);
        }
        let binding = super::computer_background::bound(outbox, work, payload)?;
        if !calls.contains(&binding.origin.tool_call_id) {
            calls.push(binding.origin.tool_call_id.clone());
        }
    }
    for call_id in calls {
        let mut found = None;
        for row in rows {
            if handled_work.contains(&row.id) {
                continue;
            }
            if matches!(
                row.status.as_str(),
                CAPABILITY_WORK_PREPARED
                    | CAPABILITY_WORK_SUPERSEDED
                    | CAPABILITY_WORK_REVOKED
                    | CAPABILITY_WORK_REVIEW_CLOSED
                    | CAPABILITY_WORK_OUTCOME_UNKNOWN
            ) {
                continue;
            }
            if row.kind != CAPABILITY_WORK_KIND
                || row.actor_id != session.actor_id
                || !crate::capability_grant_store::computer_binding::admits_work(session, row)?
                || session.current_turn_id.as_deref() != Some(row.turn_id.as_str())
            {
                return Err(invalid());
            }
            let outbox = agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(row.id))
                .one(txn)
                .await?
                .ok_or_else(invalid)?;
            let computer_original = desk_diagnose_core::future::send_phase(|| {
                super::computer_binding::original_on(txn, &outbox.dispatch_id)
            })
            .await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if outbox.computer_binding_json.is_none() {
                return Ok(false);
            }
            let binding = super::computer_background::bound(outbox, work, payload)?;
            if binding.origin.tool_call_id != call_id {
                continue;
            }
            if found.is_some() {
                return Err(invalid());
            }
            let original = desk_diagnose_core::future::send_phase(|| {
                SignalCapabilityGrantStore::original_task_terminal_on(
                    txn,
                    &outbox.dispatch_id,
                    context.provenance(),
                )
            })
            .await?
            .ok_or_else(invalid)?;
            super::computer_delivery::validate_destination(next, &original)?;
            found = Some(original);
        }
        let Some(original) = found else {
            return Ok(false);
        };
        let already_present = super::computer_delivery::validate_destination(next, &original)?;
        if !already_present {
            let content = desk_diagnose_core::image_input::recovered_result_text(
                &original.output.content,
                original.output.image_data_url.as_deref(),
            )
            .map_err(|_| invalid())?;
            next.apply_completion_with_envelope(
                &original.work.completion_event_id,
                &original.receipt.action.execution_id,
                &call_id,
                &original.receipt.action.action_request_id,
                &content,
                Some(original.receipt.envelope.clone()),
                original.output.format,
                original.output.delivery(
                    original.outcome
                        == crate::capability_grant_store::CapabilityDispatchOutcome::Failed,
                ),
                now,
            );
        }
        next.execution_state.remove(&original.receipt.action);
    }
    Ok(next.unclosed_tool_call_ids().is_empty()
        && !next.execution_state.is_running()
        && !next.execution_state.interrupted())
}
