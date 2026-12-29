//! Desired native stops commit with owner/task control; immutable results remain untouched.
use super::*;
use crate::entity::{
    agent_action_item as work, agent_capability_dispatch_outbox as dispatch,
    agent_exec_task as command,
};
use sea_orm::ActiveModelTrait;

/// Whether a stop also ends the conversation's running background services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Services {
    /// An owner stop ends the current work; resident services keep running
    /// until they are stopped one by one.
    Keep,
    /// Deleting the conversation or ending its source ends them too.
    Stop,
}

pub(crate) async fn cancel_native_actions_on<
    C: ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    session: &PersistedAgentSession,
    operation: &str,
    now_ms: i64,
    services: Services,
) -> Result<(), DbErr> {
    desk_agent_data_store::issue_reply::lifecycle::cancel_request_on(
        txn,
        &session.actor_id,
        &session.conversation_id,
        session.input_revision,
        "work_stopped",
        now_ms,
    )
    .await
    .map_err(|error| match error {
        desk_agent_data_store::AgentStoreError::Backend(error) => error,
        _ => invalid(),
    })?;
    cancel_native_actions_for_subject_on(
        txn,
        &session.conversation_id,
        &session.actor_id,
        &session.device_id,
        operation,
        now_ms,
        services,
    )
    .await
}

pub(crate) async fn cancel_native_actions_for_subject_on<
    C: ConnectionTrait + crate::config::ConfigConnection,
>(
    txn: &C,
    conversation: &str,
    actor: &str,
    device: &str,
    operation: &str,
    now_ms: i64,
    services: Services,
) -> Result<(), DbErr> {
    let now =
        sea_orm::prelude::DateTimeUtc::from_timestamp_millis(now_ms).ok_or_else(|| invalid())?;
    let mut last_work_id: i64 = 0;
    loop {
        let rows = work::Entity::find()
            .filter(work::Column::ConversationId.eq(conversation))
            .filter(work::Column::ActorId.eq(actor))
            .filter(work::Column::Id.gt(last_work_id))
            .filter(work::Column::CancelRequestedAt.is_null());
        let rows = match services {
            Services::Keep => rows.filter(work::Column::Id.not_in_subquery(
                crate::agent_exec_store::running_command_work(conversation, true),
            )),
            Services::Stop => rows,
        };
        let rows = if device.is_empty() {
            rows
        } else {
            rows.filter(work::Column::TargetDeviceId.eq(device))
        };
        let rows = rows
            .filter(
                sea_orm::Condition::any()
                    .add(work::Column::ResultJson.is_null())
                    .add(
                        work::Column::Status
                            .eq(crate::capability_grant_store::CAPABILITY_WORK_OUTCOME_UNKNOWN),
                    ),
            )
            .order_by_asc(work::Column::Id)
            .limit(200)
            .all(txn)
            .await?;
        let batch_len = rows.len();
        if let Some(last) = rows.last() {
            last_work_id = last.id;
        }
        for row in rows {
            if row.cancel_requested_at.is_some() {
                continue;
            }
            let original = dispatch::Entity::find()
                .filter(dispatch::Column::WorkId.eq(row.id))
                .one(txn)
                .await?;
            if let Some(original) = original {
                let payload: crate::capability_grant_store::CapabilityDispatchPayload =
                    serde_json::from_str(&original.payload_json).map_err(|_| invalid())?;
                if payload.work_id != row.id || payload.call_id != row.action_request_id {
                    return Err(invalid());
                }
                if original.computer_binding_json.is_some() {
                    let key = format!("owner-stop:{operation}:{}", row.id);
                    crate::capability_grant_store::SignalCapabilityGrantStore::request_computer_execution_cancel_on(
                        txn, &row.action_request_id, conversation, actor, &row.target_device_id,
                        &key, "Owner stopped this task").await?;
                    continue;
                }
            }
            // Undispatched work and commands are fenced before their next send.
            // Original command generations also receive a separate durable stop below.
            let generation = row.execution_id.clone();
            let mut active: work::ActiveModel = row.into();
            active.cancel_requested_at = Set(Some(now));
            active.cancel_requested_by = Set(Some(actor.to_owned()));
            active.cancel_generation = Set(generation);
            active.update(txn).await?;
        }
        if batch_len < 200 {
            break;
        }
    }
    let mut last_command_id: i64 = 0;
    loop {
        let commands = command::Entity::find()
            .filter(command::Column::ConversationId.eq(conversation))
            .filter(command::Column::Id.gt(last_command_id));
        let commands = match services {
            Services::Keep => {
                commands.filter(command::Column::ExecutionGeneration.not_in_subquery(
                    crate::agent_exec_store::running_commands(conversation, true),
                ))
            }
            Services::Stop => commands,
        };
        let commands = commands
            .filter(command::Column::Status.is_in(["dispatching", "running", "unknown"]))
            .filter(command::Column::CancelRequestedAt.is_null())
            .order_by_asc(command::Column::Id)
            .limit(200)
            .all(txn)
            .await?;
        let batch_len = commands.len();
        if let Some(last) = commands.last() {
            last_command_id = last.id;
        }
        for row in commands {
            if !desk_diagnose_core::subagent::valid_id(&row.execution_generation)
                || !desk_diagnose_core::subagent::valid_id(&row.exec_request_id)
            {
                return Err(invalid());
            }
            let mut active: command::ActiveModel = row.into();
            active.cancel_requested_at = Set(Some(now));
            active.cancel_requested_by = Set(Some(actor.to_owned()));
            active.update(txn).await?;
        }
        if batch_len < 200 {
            break;
        }
    }
    Ok(())
}

impl SubAgentStore {
    /// Cleanup preserves execution facts and remains available after task
    /// termination. A model's stop carries its turn's fence: the stop is
    /// written only while that turn still holds the conversation under a
    /// live lease and the current request still admits the task's device.
    pub async fn cancel_command_for_owner(
        &self,
        session_id: &str,
        actor: &str,
        device: &str,
        request_id: &str,
        generation: &str,
        fence: Option<&desk_diagnose_core::action_turn_fence::AgentTurnFence>,
    ) -> Result<bool, DbErr> {
        if !desk_diagnose_core::subagent::valid_id(request_id)
            || !desk_diagnose_core::subagent::valid_id(generation)
        {
            return Err(invalid());
        }
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let row = session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(session_id))
            .filter(session_row::Column::ActorId.eq(actor))
            .filter(session_row::Column::DeviceId.eq(device))
            .one(&txn)
            .await?
            .ok_or_else(|| invalid())?;
        let session = PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
        if session.actor_id != actor
            || session.device_id != device
            || session.conversation_id != session_id
        {
            return Err(invalid());
        }
        // A scheduled run's stop also needs its run: running, not cancelled,
        // unsettled, with live leases, under the caller's own turn.
        if let Some(fence) = fence
            && session.scheduled_request.is_some()
        {
            crate::schedule_store::admit_scheduled_task_call(&txn, fence).await?;
        }
        let lease_deadline = row.lease_deadline;
        let row = command::Entity::find()
            .filter(command::Column::ConversationId.eq(session_id))
            .filter(command::Column::ExecRequestId.eq(request_id))
            .filter(command::Column::ExecutionGeneration.eq(generation))
            .one(&txn)
            .await?
            .ok_or_else(|| invalid())?;
        if let Some(fence) = fence
            && (lease_deadline
                .is_none_or(|deadline| deadline <= desk_agent_data_store::datetime::utc_now())
                || desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
                    &session,
                    &row.target_device_id,
                )
                .ok()
                .flatten()
                .as_ref()
                    != Some(fence)
                || !desk_agent_data_store::device_roster::permits_current_target(
                    &txn,
                    &session,
                    &row.target_device_id,
                )
                .await
                .map_err(|_| invalid())?)
        {
            return Err(invalid());
        }
        if !matches!(row.status.as_str(), "dispatching" | "running" | "unknown") {
            txn.commit().await?;
            return Ok(false);
        }
        if row.cancel_requested_at.is_none() {
            let mut active: command::ActiveModel = row.into();
            active.cancel_requested_at = Set(Some(desk_agent_data_store::datetime::utc_now()));
            active.cancel_requested_by = Set(Some(actor.into()));
            active.update(&txn).await?;
        } else if row.cancel_requested_by.as_deref() != Some(actor) {
            return Err(invalid());
        }
        txn.commit().await?;
        Ok(true)
    }
}
