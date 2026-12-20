//! Command tasks of this conversation, typically resident `run_in_background`
//! commands: answering a re-entered call from the durable task, reading
//! their output and stopping them. Every task is resolved from this
//! conversation's durable records, so another conversation's task is refused.

use super::*;
use crate::agent_exec_store::{STATUS_DISPATCHING, STATUS_DONE, STATUS_RUNNING, STATUS_UNKNOWN};
use crate::entity::agent_exec_task;
use desk_agent_protocol::edge_exec::EdgeExecDisposition;
use desk_agent_protocol::exec_lifecycle::{ExecOutputTail, ExecState};
use desk_diagnose_core::seam::{StopTaskOutcome, TaskOutputRead};
use desk_diagnose_core::wait_tools::{StoredTaskOutput, TaskOutputStatus, TaskTerminalMeta};

/// How long `stop_task` waits for the stopped command's terminal result.
const STOP_WAIT: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(250);

fn not_own_task() -> AgentError {
    error(
        AgentErrorKind::InvalidInput,
        "background_task_id does not name a command of this conversation",
        false,
        true,
    )
}

fn run_ended() -> AgentError {
    error(
        AgentErrorKind::InvalidInput,
        "this scheduled run no longer holds the conversation",
        false,
        true,
    )
}

fn now_ms() -> Result<u64, AgentError> {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| {
        error(
            AgentErrorKind::Internal,
            "system clock predates the Unix epoch",
            false,
            false,
        )
    })
}

struct CurrentTaskOutput {
    status: TaskOutputStatus,
    tail: ExecOutputTail,
    terminal: Option<TaskTerminalMeta>,
    settled_task: Option<(agent_exec_task::Model, bool)>,
}

fn stored_task_output(task: &agent_exec_task::Model, max_bytes: u32) -> StoredTaskOutput {
    let outcome = task
        .disposition_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<EdgeExecDisposition>(json).ok())
        .and_then(|disposition| match disposition {
            EdgeExecDisposition::Executed { outcome } => Some(outcome),
            _ => None,
        });
    desk_diagnose_core::wait_tools::stored_task_output(
        outcome.as_ref(),
        task.result_text.as_deref().unwrap_or_default(),
        max_bytes,
    )
}

fn exited_from_stored(task: agent_exec_task::Model, max_bytes: u32) -> CurrentTaskOutput {
    let stored = stored_task_output(&task, max_bytes);
    CurrentTaskOutput {
        status: TaskOutputStatus::Exited,
        tail: stored.tail,
        terminal: stored.terminal,
        settled_task: Some((task, stored.complete_streams)),
    }
}

impl SignalAiAgentTools {
    fn exec_store(&self) -> crate::agent_exec_store::SignalAgentExecStore {
        crate::agent_exec_store::SignalAgentExecStore::new(self.db.clone())
    }

    /// The command task `task_id` of this conversation.
    async fn own_command_task(&self, task_id: &str) -> Result<agent_exec_task::Model, AgentError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ExecRequestId.eq(task_id))
            .filter(agent_exec_task::Column::ConversationId.eq(&self.run_id))
            .one(&self.db)
            .await
            .map_err(|_| completion::invalid())?
            .ok_or_else(not_own_task)
    }

    /// The result origin frozen when the command was dispatched.
    async fn command_origin(
        &self,
        task: &agent_exec_task::Model,
    ) -> Result<desk_diagnose_core::action_result::ActionResultOrigin, AgentError> {
        let original = crate::capability_grant_store::computer_binding::original_on(
            &self.db,
            &task.execution_generation,
        )
        .await
        .map_err(|_| completion::invalid())?;
        let (_, work, payload) = original.as_ref();
        let origin = payload
            .command_origin
            .clone()
            .ok_or_else(completion::invalid)?;
        let grant = {
            use crate::entity::agent_capability_grant as grant;
            use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
            grant::Entity::find()
                .filter(
                    grant::Column::GrantId
                        .eq(payload.require_grant().map_err(|_| not_own_task())?),
                )
                .one(&self.db)
                .await
                .map_err(|_| completion::invalid())?
                .map(|row| row.status)
        };
        if payload.call_id != task.exec_request_id
            || work.conversation_id != task.conversation_id
            || origin.turn_fence.conversation_id != task.conversation_id
            || origin.tool_call_id != task.tool_call_id
        {
            return Err(completion::invalid());
        }
        // A revoked command authority no longer releases the command's data.
        if grant.as_deref() != Some(crate::capability_grant_store::GRANT_STATUS_ACTIVE) {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "the command's authority was revoked; its output is not available",
                false,
                true,
            ));
        }
        Ok(origin)
    }

    /// Answer a re-entered background command call from its durable task:
    /// its task id while it is in flight, its result once it settled, and
    /// unknown only after its dispatch deadline passed without run evidence.
    pub(super) async fn background_reentry(
        &self,
        task: agent_exec_task::Model,
    ) -> Result<ExecOutcome, AgentError> {
        let action = desk_diagnose_core::session::ActionIdentity::agent_exec(
            task.id,
            &task.exec_request_id,
            &task.execution_generation,
        );
        match task.status.as_str() {
            STATUS_DISPATCHING | STATUS_RUNNING => Ok(ExecOutcome::Dispatched(action)),
            STATUS_DONE => {
                let Some((output, receipt)) = self.exec_store().command_result(&task).await? else {
                    return Ok(ExecOutcome::Unknown(action));
                };
                let failed = crate::agent_exec_store::command_failed(&task);
                let event_id = Some(task.event_id);
                let data_envelope = Some(receipt.envelope);
                if failed {
                    Ok(ExecOutcome::Failed {
                        output,
                        event_id,
                        data_envelope,
                    })
                } else {
                    Ok(ExecOutcome::Executed {
                        output,
                        event_id,
                        data_envelope,
                    })
                }
            }
            _ => Ok(ExecOutcome::Unknown(action)),
        }
    }

    /// The status and output tail of `task` as the host or its device knows
    /// it now.
    async fn current_output(
        &self,
        task: agent_exec_task::Model,
        max_bytes: u32,
    ) -> Result<CurrentTaskOutput, AgentError> {
        match task.status.as_str() {
            STATUS_DONE => return Ok(exited_from_stored(task, max_bytes)),
            STATUS_UNKNOWN => {
                return Err(error(
                    AgentErrorKind::InvalidInput,
                    "the outcome of this task is unknown; its output is not available",
                    false,
                    true,
                ));
            }
            _ => {}
        }
        let pending = crate::agent_exec::global_agent_exec_pending();
        let host = self
            .connections
            .read()
            .await
            .current_oss_server(&task.target_device_id)
            .filter(|host| !host.lifecycle.is_retired())
            .cloned()
            .ok_or_else(|| {
                error(
                    AgentErrorKind::TargetOffline,
                    "the device running this task is offline; read its output again after it reconnects",
                    true,
                    true,
                )
            })?;
        let reply = desk_diagnose_core::future::boxed(|| {
            crate::agent_exec::read_output_on(
                &pending,
                &host,
                &task.execution_generation,
                max_bytes,
            )
        })
        .await?
        .ok_or_else(|| {
            error(
                AgentErrorKind::TargetOffline,
                "the device did not answer the output read in time",
                true,
                true,
            )
        })?;
        match reply.state {
            ExecState::Reserved | ExecState::Running => {
                return Ok(CurrentTaskOutput {
                    status: TaskOutputStatus::Running,
                    tail: desk_diagnose_core::wait_tools::answered_tail(
                        reply.output_tail,
                        TaskOutputStatus::Running,
                    )?,
                    terminal: None,
                    settled_task: None,
                });
            }
            ExecState::Unknown => {
                return Err(error(
                    AgentErrorKind::TargetOffline,
                    "the device has no record of this task right now; read its output again later",
                    true,
                    true,
                ));
            }
            ExecState::Terminal | ExecState::Indeterminate | ExecState::SpawnFailed => {}
        }
        // The read answer never carries the stored result. Settle from the
        // host's own record, asking the device's state again when the
        // record has not settled yet, and answer with the stored tail.
        let mut current = self
            .exec_store()
            .find(&task.exec_request_id, &task.execution_generation)
            .await?
            .ok_or_else(not_own_task)?;
        if current.status != STATUS_DONE
            && crate::agent_exec_store::run_mode(&current).is_background()
        {
            desk_diagnose_core::future::boxed(|| {
                crate::agent_exec::reconcile_background(
                    &self.db,
                    &self.connections,
                    &pending,
                    &current,
                )
            })
            .await?;
            current = self
                .exec_store()
                .find(&task.exec_request_id, &task.execution_generation)
                .await?
                .ok_or_else(not_own_task)?;
        }
        if current.status == STATUS_DONE {
            return Ok(exited_from_stored(current, max_bytes));
        }
        Ok(CurrentTaskOutput {
            status: TaskOutputStatus::Exited,
            tail: desk_diagnose_core::wait_tools::answered_tail(
                reply.output_tail,
                TaskOutputStatus::Exited,
            )?,
            terminal: None,
            settled_task: None,
        })
    }

    /// Read the status and output tail of one command task of this
    /// conversation for the model of the current turn.
    pub(super) async fn read_command_task_output(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        task_id: &str,
        max_bytes: u32,
    ) -> Result<TaskOutputRead, AgentError> {
        let task = self.own_command_task(task_id).await?;
        // Neither a device read nor a stored tail leaves the request's devices.
        crate::agent_exec::admit_task_device(&self.db, session, &task.target_device_id).await?;
        if session.scheduled_request.is_some() {
            // A scheduled turn reads only while its run still holds the
            // conversation under this turn.
            let fence = desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
                session,
                &task.target_device_id,
            )
            .ok()
            .flatten()
            .ok_or_else(run_ended)?;
            let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
                .await
                .map_err(|_| completion::invalid())?;
            crate::schedule_store::admit_scheduled_task_call(&txn, &fence)
                .await
                .map_err(|_| run_ended())?;
        }
        let policy = self
            .model_egress_policy
            .as_ref()
            .ok_or_else(completion::invalid)?;
        let initial_origin = self.command_origin(&task).await?;
        // Only the public status is given before the output is authorized
        // for this model.
        desk_diagnose_core::wait_tools::authorize_task_output_read(
            &initial_origin,
            task_id,
            if task.status == STATUS_DONE {
                TaskOutputStatus::Exited
            } else {
                TaskOutputStatus::Running
            },
            &policy.destination,
            now_ms()?,
        )?;
        let current =
            desk_diagnose_core::future::boxed(|| self.current_output(task.clone(), max_bytes))
                .await?;
        let current_task = self.own_command_task(task_id).await?;
        if current_task.id != task.id
            || current_task.execution_generation != task.execution_generation
            || current_task.target_device_id != task.target_device_id
        {
            return Err(not_own_task());
        }
        // Neither a device read nor a stored tail leaves the request's devices.
        crate::agent_exec::admit_task_device(&self.db, session, &task.target_device_id).await?;
        if session.scheduled_request.is_some() {
            // A scheduled turn reads only while its run still holds the
            // conversation under this turn.
            let fence = desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
                session,
                &task.target_device_id,
            )
            .ok()
            .flatten()
            .ok_or_else(run_ended)?;
            let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity)
                .await
                .map_err(|_| completion::invalid())?;
            crate::schedule_store::admit_scheduled_task_call(&txn, &fence)
                .await
                .map_err(|_| run_ended())?;
        }
        let policy = self
            .model_egress_policy
            .as_ref()
            .ok_or_else(completion::invalid)?;
        let origin = self.command_origin(&current_task).await?;
        let (mut read, trimmed) = desk_diagnose_core::wait_tools::task_output_read_with_meta(
            &origin,
            task_id,
            current.status,
            &current.tail,
            current.terminal.as_ref(),
            &policy.destination,
            &format!("task-output-{}", uuid::Uuid::new_v4()),
            now_ms()?,
        )?;
        if session.scheduled_request.is_none()
            && !trimmed
            && let Some((settled_task, true)) = current.settled_task
            && let Some((output, receipt)) = self.exec_store().command_result(&settled_task).await?
            && output.content.len() <= desk_diagnose_core::conversation_attachment::MAX_JSON_BYTES
        {
            SignalCapabilityGrantStore::new(self.db.clone())
                .record_dispatch_completion(
                    &CapabilityDispatchCompletion {
                        dispatch_id: settled_task.execution_generation.clone(),
                        call_id: settled_task.exec_request_id.clone(),
                        generation: 1,
                        outcome: CapabilityDispatchOutcome::Succeeded,
                        result_digest_sha256: receipt.result_sha256.clone(),
                    },
                    now_ms()?,
                )
                .await
                .map_err(|db_error| {
                    error(
                        AgentErrorKind::Internal,
                        format!("failed to persist read command completion: {db_error}"),
                        false,
                        false,
                    )
                })?;
            read.completion = Some(Box::new(desk_diagnose_core::seam::CommandCompletion {
                failed: crate::agent_exec_store::command_failed(&settled_task),
                action: receipt.action,
                original_call_id: settled_task.tool_call_id,
                output,
                event_id: settled_task.event_id,
                data_envelope: Some(receipt.envelope),
            }));
        }
        Ok(read)
    }

    /// Durably request that one command task of this conversation stops and
    /// wait a bounded time for its terminal result.
    pub(super) async fn stop_command_task(
        &self,
        session: &desk_diagnose_core::session::PersistedAgentSession,
        task_id: &str,
    ) -> Result<StopTaskOutcome, AgentError> {
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let task = self.own_command_task(task_id).await?;
        crate::agent_exec::admit_task_device(&self.db, session, &task.target_device_id).await?;
        // The stop is written only under this turn's fence for the device.
        let fence = desk_diagnose_core::action_turn_fence::AgentTurnFence::for_device(
            session,
            &task.target_device_id,
        )
        .map_err(|_| crate::agent_exec::outside_request())?;
        if task.status == STATUS_DONE {
            return Err(error(
                AgentErrorKind::InvalidInput,
                "this task already ended; its result is delivered automatically",
                false,
                true,
            ));
        }
        let session = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&self.run_id))
            .filter(crate::entity::agent_session::Column::ActorId.eq(&self.actor_id))
            .one(&self.db)
            .await
            .map_err(|_| completion::invalid())?
            .ok_or_else(completion::invalid)?;
        crate::agent_subagent_store::SubAgentStore::new(self.db.clone())
            .cancel_command_for_owner(
                &self.run_id,
                &self.actor_id,
                &session.device_id,
                &task.exec_request_id,
                &task.execution_generation,
                fence.as_ref(),
            )
            .await
            .map_err(|_| {
                error(
                    AgentErrorKind::InvalidInput,
                    "the stop was not requested: this turn no longer holds the conversation or the task is not this conversation's",
                    false,
                    true,
                )
            })?;
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        loop {
            let current = self
                .exec_store()
                .find(&task.exec_request_id, &task.execution_generation)
                .await?
                .ok_or_else(not_own_task)?;
            if current.status == STATUS_DONE {
                return desk_diagnose_core::future::boxed(|| self.stopped(current)).await;
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(StopTaskOutcome::StopRequested);
            }
            tokio::time::sleep(STOP_POLL).await;
        }
    }

    /// The stop call's result for a task that settled within the stop wait:
    /// the command's own receipt under its stable delivery id.
    async fn stopped(&self, task: agent_exec_task::Model) -> Result<StopTaskOutcome, AgentError> {
        let Some((output, receipt)) = self.exec_store().command_result(&task).await? else {
            return Ok(StopTaskOutcome::StopRequested);
        };
        SignalCapabilityGrantStore::new(self.db.clone())
            .record_dispatch_completion(
                &CapabilityDispatchCompletion {
                    dispatch_id: task.execution_generation.clone(),
                    call_id: task.exec_request_id.clone(),
                    generation: 1,
                    outcome: CapabilityDispatchOutcome::Succeeded,
                    result_digest_sha256: receipt.result_sha256.clone(),
                },
                now_ms()?,
            )
            .await
            .map_err(|db_error| {
                error(
                    AgentErrorKind::Internal,
                    format!("failed to persist stopped command completion: {db_error}"),
                    false,
                    false,
                )
            })?;
        Ok(StopTaskOutcome::Stopped {
            action: receipt.action,
            failed: crate::agent_exec_store::command_failed(&task),
            original_call_id: task.tool_call_id,
            output,
            event_id: task.event_id,
            data_envelope: Some(receipt.envelope),
        })
    }
}
