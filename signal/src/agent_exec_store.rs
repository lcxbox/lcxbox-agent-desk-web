//! Durable background executions for the single-node OSS signal brain.

use crate::config::connection::DatabaseConnection;
use std::time::Duration;

use desk_agent_protocol::edge_exec::EdgeExecDisposition;
use desk_agent_protocol::exec::ExecRunMode;
use desk_agent_protocol::{AgentError, AgentErrorKind, AgentOutcome};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};

use crate::agent_session_store::{CompletionInput, EventAppend, SignalAgentSessionStore};
use crate::entity::agent_exec_task;
use desk_diagnose_core::{action_result::ActionResultReceipt, seam::ToolRunOutput};

pub const STATUS_DISPATCHING: &str = "dispatching";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_DONE: &str = "done";
pub const STATUS_UNKNOWN: &str = "unknown";
pub const DELIVERY_PENDING: &str = "pending";
pub const DELIVERY_PUBLISHED: &str = "published";
pub const DELIVERY_CONSUMED: &str = "consumed";
pub const RUN_MODE_FOREGROUND: &str = "foreground";
pub const RUN_MODE_BACKGROUND: &str = "background";
const PUBLISH_PAGE: u64 = 32;

/// The stored value of a run mode.
pub(crate) fn run_mode_value(run_mode: ExecRunMode) -> &'static str {
    match run_mode {
        ExecRunMode::Foreground => RUN_MODE_FOREGROUND,
        ExecRunMode::Background => RUN_MODE_BACKGROUND,
    }
}

/// The dispatch generations of a conversation's running commands, or of its
/// running background services only. A command whose outcome became unknown is
/// no longer running.
pub(crate) fn running_commands(
    conversation: &str,
    services_only: bool,
) -> sea_orm::sea_query::SelectStatement {
    use sea_orm::QueryTrait;
    let query = agent_exec_task::Entity::find()
        .select_only()
        .column(agent_exec_task::Column::ExecutionGeneration)
        .filter(agent_exec_task::Column::ConversationId.eq(conversation))
        .filter(agent_exec_task::Column::Status.is_in([STATUS_DISPATCHING, STATUS_RUNNING]));
    if services_only {
        query.filter(agent_exec_task::Column::RunMode.eq(RUN_MODE_BACKGROUND))
    } else {
        query
    }
    .into_query()
}

/// The work items of the commands [`running_commands`] selects.
pub(crate) fn running_command_work(
    conversation: &str,
    services_only: bool,
) -> sea_orm::sea_query::SelectStatement {
    use crate::entity::agent_capability_dispatch_outbox as dispatch;
    use sea_orm::QueryTrait;
    dispatch::Entity::find()
        .select_only()
        .column(dispatch::Column::WorkId)
        .filter(
            dispatch::Column::DispatchId.in_subquery(running_commands(conversation, services_only)),
        )
        .into_query()
}

/// The run mode a task was dispatched with.
/// Close the task tool calls an interrupted turn left without a result. A
/// stop reports the stop intent of the original command task it names; no
/// task tool runs again.
pub(crate) async fn close_task_controls_on<C: sea_orm::ConnectionTrait>(
    db: &C,
    session: &mut desk_diagnose_core::session::PersistedAgentSession,
) -> Result<(), sea_orm::DbErr> {
    let mut stopped = std::collections::BTreeSet::new();
    for open in session.open_task_controls() {
        let Some(task) = open.stop_task_id else {
            continue;
        };
        if agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ConversationId.eq(&session.conversation_id))
            .filter(agent_exec_task::Column::ExecRequestId.eq(&task))
            .filter(agent_exec_task::Column::CancelRequestedAt.is_not_null())
            .one(db)
            .await?
            .is_some()
        {
            stopped.insert(task);
        }
    }
    session
        .close_task_controls(&stopped)
        .map_err(|_| sea_orm::DbErr::Custom("task tool recovery failed".into()))?;
    Ok(())
}

pub(crate) fn run_mode(task: &agent_exec_task::Model) -> ExecRunMode {
    if task.run_mode == RUN_MODE_BACKGROUND {
        ExecRunMode::Background
    } else {
        ExecRunMode::Foreground
    }
}

/// A background command whose dispatch deadline passed without evidence that
/// the device runs it: the only way such a command becomes unknown.
fn unconfirmed_dispatch() -> EdgeExecDisposition {
    EdgeExecDisposition::ExecutionStateUnknown {
        reason:
            "the device did not confirm running the background command before its dispatch deadline"
                .into(),
    }
}

struct CommandResult {
    output: ToolRunOutput,
    receipt: ActionResultReceipt,
    input: CompletionInput,
}

pub(crate) fn command_failed(task: &agent_exec_task::Model) -> bool {
    task.disposition_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<EdgeExecDisposition>(json).ok())
        .is_some_and(|result| {
            !matches!(
                result,
                EdgeExecDisposition::Executed {
                    outcome: AgentOutcome::Ok(_)
                }
            )
        })
}

pub(crate) fn output_format(
    task: &agent_exec_task::Model,
) -> desk_diagnose_core::seam::ToolOutputFormat {
    use desk_diagnose_core::seam::ToolOutputFormat;
    match task
        .disposition_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<EdgeExecDisposition>(json).ok())
    {
        Some(EdgeExecDisposition::Executed { outcome }) => ToolOutputFormat::outcome(&outcome),
        _ => ToolOutputFormat::Text,
    }
}

fn internal(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: message.into(),
        retryable: false,
        safe_for_model: false,
        error_code: None,
    }
}

fn disposition_text(disposition: &EdgeExecDisposition) -> Option<String> {
    match disposition {
        EdgeExecDisposition::Executed { outcome } => Some(match outcome {
            AgentOutcome::Ok(output) => {
                serde_json::to_string(output).unwrap_or_else(|_| "{}".to_string())
            }
            AgentOutcome::Err(error) if error.safe_for_model => {
                format!("execution failed: {}", error.message)
            }
            AgentOutcome::Err(_) => "execution failed".to_string(),
        }),
        EdgeExecDisposition::RejectedBeforeDispatch { error }
        | EdgeExecDisposition::DispatchFailedBeforeWorker { error }
        | EdgeExecDisposition::HostAtCapacity { error } => Some(if error.safe_for_model {
            format!("execution did not complete: {}", error.message)
        } else {
            "execution did not complete".to_string()
        }),
        EdgeExecDisposition::ExecutionStateUnknown { .. } => None,
    }
}

#[derive(Clone)]
pub struct SignalAgentExecStore {
    db: DatabaseConnection,
}

impl SignalAgentExecStore {
    /// Reconstruct only from the frozen dispatch origin and persist the first
    /// receipt before delivery. No current input/model may relabel this result.
    pub(crate) async fn command_result(
        &self,
        task: &agent_exec_task::Model,
    ) -> Result<
        Option<(
            desk_diagnose_core::seam::ToolRunOutput,
            desk_diagnose_core::action_result::ActionResultReceipt,
        )>,
        AgentError,
    > {
        Self::command_result_on(&self.db, task).await
    }

    /// Use the caller's connection so receipt persistence can commit or roll back
    /// with the original scheduled session and occurrence, without a nested transaction.
    pub(crate) async fn command_result_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        task: &agent_exec_task::Model,
    ) -> Result<
        Option<(
            desk_diagnose_core::seam::ToolRunOutput,
            desk_diagnose_core::action_result::ActionResultReceipt,
        )>,
        AgentError,
    > {
        Ok(Self::command_result_with_input_on(db, task)
            .await?
            .map(|result| (result.output, result.receipt)))
    }

    async fn command_result_with_input_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        db: &C,
        task: &agent_exec_task::Model,
    ) -> Result<Option<CommandResult>, AgentError> {
        use crate::{
            capability_grant_store::CapabilityDispatchPayload,
            entity::agent_capability_dispatch_outbox as outbox,
        };
        if task.status != STATUS_DONE {
            return Ok(None);
        }
        let original = agent_exec_task::Entity::find_by_id(task.id)
            .one(db)
            .await
            .map_err(|_| internal("original command task unavailable"))?
            .ok_or_else(|| internal("original command task missing"))?;
        if original.exec_request_id != task.exec_request_id
            || original.execution_generation != task.execution_generation
            || original.conversation_id != task.conversation_id
            || original.tool_call_id != task.tool_call_id
            || original.target_connection_id != task.target_connection_id
            || original.target_device_id != task.target_device_id
            || original.status != task.status
            || original.disposition_json != task.disposition_json
            || original.result_text != task.result_text
            || original.event_id != task.event_id
        {
            return Err(internal("command result differs from its durable task"));
        }
        let task = &original;
        for _ in 0..3 {
            let Some(row) = outbox::Entity::find()
                .filter(outbox::Column::DispatchId.eq(&task.execution_generation))
                .one(db)
                .await
                .map_err(|_| internal("command origin unavailable"))?
            else {
                return Ok(None);
            };
            let mut payload: CapabilityDispatchPayload = serde_json::from_str(&row.payload_json)
                .map_err(|_| internal("invalid command origin"))?;
            let origin = payload
                .command_origin
                .as_ref()
                .ok_or_else(|| internal("command origin is missing"))?;
            if payload.call_id != task.exec_request_id
                || payload.dispatch_id != task.execution_generation
                || origin.tool_name != desk_agent_protocol::tool_names::COMMAND_RUN
                || origin.tool_call_id != task.tool_call_id
                || origin.turn_fence.conversation_id != task.conversation_id
            {
                return Err(internal("command result does not match original dispatch"));
            }
            let output = desk_diagnose_core::seam::ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: payload.authorization,
                format: output_format(task),
                content: task
                    .result_text
                    .clone()
                    .ok_or_else(|| internal("command result is missing"))?,
                image_data_url: None,
                document_preview: None,
            };
            let action = desk_diagnose_core::session::ActionIdentity::agent_exec(
                task.id,
                &task.exec_request_id,
                &task.execution_generation,
            );
            let input = CompletionInput::Command {
                input_revision: origin.turn_fence.input_revision,
                control_revision: origin.turn_fence.control_revision,
                service: run_mode(task).is_background(),
                device_id: task.target_device_id.clone(),
                turn_id: origin.turn_fence.turn_id.clone(),
            };
            if let Some(receipt) = payload.command_receipt {
                receipt.validate_for(origin, action, 1, &output)?;
                return Ok(Some(CommandResult {
                    output,
                    receipt,
                    input,
                }));
            }
            let settled_at = task
                .updated_at
                .timestamp_millis()
                .try_into()
                .map_err(|_| internal("invalid command result clock"))?;
            // A background command's notification window opens at its first
            // durable terminal time, the time this first receipt records; its
            // export window ends with it.
            let mut origin = origin.clone();
            if origin
                .command_completion
                .as_ref()
                .is_some_and(|completion| completion.expires_at_unix_ms.is_none())
            {
                origin.open_command_notification_window(settled_at)?;
                if let Some(export) = payload.command_export.as_mut() {
                    export.open_notification_window(origin.retention.expires_at_unix_ms);
                }
                payload.command_origin = Some(origin.clone());
            }
            let receipt = origin.receipt(action, 1, settled_at, &output)?;
            payload.command_receipt = Some(receipt.clone());
            let saved = outbox::Entity::update_many()
                .col_expr(
                    outbox::Column::PayloadJson,
                    Expr::value(
                        serde_json::to_string(&payload)
                            .map_err(|_| internal("invalid command receipt"))?,
                    ),
                )
                .filter(outbox::Column::Id.eq(row.id))
                .filter(outbox::Column::PayloadJson.eq(row.payload_json))
                .exec(db)
                .await
                .map_err(|_| internal("command receipt could not be saved"))?;
            if saved.rows_affected == 1 {
                return Ok(Some(CommandResult {
                    output,
                    receipt,
                    input,
                }));
            }
        }
        Err(internal("command receipt changed concurrently"))
    }

    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        exec_request_id: &str,
        execution_generation: &str,
        conversation_id: &str,
        tool_call_id: &str,
        target_connection_id: &str,
        target_device_id: &str,
        deadline: sea_orm::prelude::DateTimeUtc,
    ) -> Result<agent_exec_task::Model, AgentError> {
        let now = desk_agent_data_store::datetime::utc_now();
        let event_id = format!("signal-exec:{exec_request_id}:done");
        agent_exec_task::ActiveModel {
            exec_request_id: Set(exec_request_id.to_string()),
            execution_generation: Set(execution_generation.to_string()),
            conversation_id: Set(conversation_id.to_string()),
            tool_call_id: Set(tool_call_id.to_string()),
            target_connection_id: Set(target_connection_id.to_string()),
            target_device_id: Set(target_device_id.to_string()),
            status: Set(STATUS_DISPATCHING.to_string()),
            disposition_json: Set(None),
            result_text: Set(None),
            event_id: Set(event_id),
            delivery_state: Set(DELIVERY_PENDING.to_string()),
            cancel_requested_at: Set(None),
            cancel_requested_by: Set(None),
            run_mode: Set(RUN_MODE_FOREGROUND.to_string()),
            deadline: Set(Some(deadline)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .map_err(|e| internal(format!("create agent execution task: {e}")))
    }

    pub async fn mark_running(&self, execution_generation: &str) -> Result<(), AgentError> {
        agent_exec_task::Entity::update_many()
            .col_expr(agent_exec_task::Column::Status, Expr::value(STATUS_RUNNING))
            .col_expr(
                agent_exec_task::Column::UpdatedAt,
                Expr::value(desk_agent_data_store::datetime::utc_now()),
            )
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .filter(agent_exec_task::Column::Status.eq(STATUS_DISPATCHING))
            .exec(&self.db)
            .await
            .map(|_| ())
            .map_err(|e| internal(format!("mark agent execution running: {e}")))
    }

    pub async fn mark_unsent(&self, execution_generation: &str) -> Result<(), AgentError> {
        agent_exec_task::Entity::update_many()
            .col_expr(agent_exec_task::Column::Status, Expr::value(STATUS_DONE))
            .col_expr(
                agent_exec_task::Column::DeliveryState,
                Expr::value(DELIVERY_CONSUMED),
            )
            .col_expr(
                agent_exec_task::Column::ResultText,
                Expr::value(Some("execution was not sent to the host".to_string())),
            )
            .col_expr(
                agent_exec_task::Column::UpdatedAt,
                Expr::value(desk_agent_data_store::datetime::utc_now()),
            )
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .filter(agent_exec_task::Column::Status.eq(STATUS_DISPATCHING))
            .exec(&self.db)
            .await
            .map(|_| ())
            .map_err(|e| internal(format!("settle unsent agent execution: {e}")))
    }

    /// Keep a device change report only when it matches the snapshot roots of
    /// the approved plan behind `execution_generation`. A report authorizes
    /// later restores, so one the plan does not admit (or any report for an
    /// execution without roots) is dropped before the result is stored or
    /// delivered.
    pub async fn admit_file_changes(
        &self,
        execution_generation: &str,
        disposition: &mut EdgeExecDisposition,
    ) {
        let EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(output)),
        } = disposition
        else {
            return;
        };
        if output.file_changes.is_none() {
            return;
        }
        let roots = match self.command_snapshot_roots(execution_generation).await {
            Ok(roots) => roots,
            Err(error) => {
                log::warn!(
                    "[agent-exec] snapshot roots unavailable; dropping the change report: {}",
                    error.message
                );
                Vec::new()
            }
        };
        if let Err(reason) = output.validate_file_changes(&roots) {
            log::warn!("[agent-exec] dropped a device change report: {reason}");
            output.file_changes = None;
        }
    }

    async fn command_snapshot_roots(
        &self,
        execution_generation: &str,
    ) -> Result<Vec<desk_agent_protocol::exec::ExecSnapshotRoot>, AgentError> {
        use crate::entity::agent_capability_dispatch_outbox as outbox;
        let Some(row) = outbox::Entity::find()
            .filter(outbox::Column::DispatchId.eq(execution_generation))
            .one(&self.db)
            .await
            .map_err(|e| internal(format!("load command dispatch: {e}")))?
        else {
            return Ok(Vec::new());
        };
        serde_json::from_str::<crate::capability_grant_store::CapabilityDispatchPayload>(
            &row.payload_json,
        )
        .map(|payload| payload.command_snapshot_roots)
        .map_err(|e| internal(format!("decode command dispatch: {e}")))
    }

    /// Persist the terminal before waking any foreground waiter. A duplicate host
    /// result is harmless because only a non-terminal row may transition.
    pub async fn finalize(
        &self,
        source_connection_id: &str,
        execution_generation: &str,
        disposition: &EdgeExecDisposition,
    ) -> Result<Option<agent_exec_task::Model>, AgentError> {
        let Some(row) = self.find_by_generation(execution_generation).await? else {
            return Ok(None);
        };
        if row.target_connection_id != source_connection_id {
            return Ok(None);
        }
        self.finalize_row(row, disposition).await
    }

    /// Settle a task from the current connection of the device it was
    /// dispatched to, after its dispatch connection went away. The caller
    /// resolves `current_connection_id` as that device's current host.
    pub async fn finalize_from_reconnected_host(
        &self,
        device_id: &str,
        current_connection_id: &str,
        execution_generation: &str,
        disposition: &EdgeExecDisposition,
    ) -> Result<Option<agent_exec_task::Model>, AgentError> {
        let Some(row) = self.find_by_generation(execution_generation).await? else {
            return Ok(None);
        };
        if row.target_device_id != device_id || row.target_connection_id == current_connection_id {
            return Ok(None);
        }
        self.finalize_row(row, disposition).await
    }

    /// Tasks that have not settled yet, in id order after `after`.
    pub async fn unsettled(
        &self,
        after: i64,
        limit: u64,
    ) -> Result<Vec<agent_exec_task::Model>, AgentError> {
        agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::Id.gt(after))
            .filter(agent_exec_task::Column::Status.is_in([
                STATUS_DISPATCHING,
                STATUS_RUNNING,
                STATUS_UNKNOWN,
            ]))
            .order_by_asc(agent_exec_task::Column::Id)
            .limit(limit)
            .all(&self.db.read())
            .await
            .map_err(|e| internal(format!("load unsettled agent executions: {e}")))
    }

    /// Record the first `Reserved` or `Running` report of a background
    /// command's generation: the device runs it, so its dispatch deadline no
    /// longer applies. An unknown or settled task is not revived.
    pub async fn confirm_background_running(
        &self,
        execution_generation: &str,
    ) -> Result<bool, AgentError> {
        agent_exec_task::Entity::update_many()
            .col_expr(agent_exec_task::Column::Status, Expr::value(STATUS_RUNNING))
            .col_expr(
                agent_exec_task::Column::Deadline,
                Expr::value(Option::<sea_orm::prelude::DateTimeUtc>::None),
            )
            .col_expr(
                agent_exec_task::Column::UpdatedAt,
                Expr::value(desk_agent_data_store::datetime::utc_now()),
            )
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .filter(agent_exec_task::Column::RunMode.eq(RUN_MODE_BACKGROUND))
            .filter(agent_exec_task::Column::Status.is_in([STATUS_DISPATCHING, STATUS_RUNNING]))
            .filter(agent_exec_task::Column::Deadline.is_not_null())
            .exec(&self.db)
            .await
            .map(|changed| changed.rows_affected == 1)
            .map_err(|e| internal(format!("confirm background execution: {e}")))
    }

    /// Settle a background command as unknown when its dispatch deadline has
    /// passed without run evidence. Its result is delivered like any unknown
    /// outcome; a real terminal result arriving later still settles it.
    pub async fn expire_unconfirmed_background(
        &self,
        execution_generation: &str,
        now: sea_orm::prelude::DateTimeUtc,
    ) -> Result<bool, AgentError> {
        let disposition = unconfirmed_dispatch();
        let changed = agent_exec_task::Entity::update_many()
            .col_expr(agent_exec_task::Column::Status, Expr::value(STATUS_UNKNOWN))
            .col_expr(
                agent_exec_task::Column::DispositionJson,
                Expr::value(Some(serde_json::to_string(&disposition).map_err(|e| {
                    internal(format!("encode agent execution result: {e}"))
                })?)),
            )
            .col_expr(
                agent_exec_task::Column::ResultText,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                agent_exec_task::Column::DeliveryState,
                Expr::value(DELIVERY_PENDING),
            )
            .col_expr(agent_exec_task::Column::UpdatedAt, Expr::value(now))
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .filter(agent_exec_task::Column::RunMode.eq(RUN_MODE_BACKGROUND))
            .filter(agent_exec_task::Column::Status.is_in([STATUS_DISPATCHING, STATUS_RUNNING]))
            .filter(agent_exec_task::Column::Deadline.lte(now))
            .exec(&self.db)
            .await
            .map_err(|e| internal(format!("expire background execution: {e}")))?;
        Ok(changed.rows_affected == 1)
    }

    async fn finalize_row(
        &self,
        row: agent_exec_task::Model,
        disposition: &EdgeExecDisposition,
    ) -> Result<Option<agent_exec_task::Model>, AgentError> {
        let execution_generation = row.execution_generation.clone();
        let execution_generation = execution_generation.as_str();
        let unknown = matches!(
            disposition,
            EdgeExecDisposition::ExecutionStateUnknown { .. }
        );
        // A background command becomes unknown only when its dispatch deadline
        // passes without run evidence (`expire_unconfirmed_background`). Any
        // other unknown answer leaves it as it is for the state reconcile.
        if row.status == STATUS_DONE
            || (unknown && (row.status == STATUS_UNKNOWN || run_mode(&row).is_background()))
        {
            return Ok(Some(row));
        }
        let status = if matches!(
            disposition,
            EdgeExecDisposition::ExecutionStateUnknown { .. }
        ) {
            STATUS_UNKNOWN
        } else {
            STATUS_DONE
        };
        let disposition_json = serde_json::to_string(disposition)
            .map_err(|e| internal(format!("encode agent execution result: {e}")))?;
        let received_at = desk_agent_data_store::datetime::utc_now();
        let changed = agent_exec_task::Entity::update_many()
            .col_expr(agent_exec_task::Column::Status, Expr::value(status))
            .col_expr(
                agent_exec_task::Column::DispositionJson,
                Expr::value(Some(disposition_json)),
            )
            .col_expr(
                agent_exec_task::Column::ResultText,
                Expr::value(disposition_text(disposition)),
            )
            .col_expr(
                agent_exec_task::Column::DeliveryState,
                Expr::value(DELIVERY_PENDING),
            )
            .col_expr(agent_exec_task::Column::UpdatedAt, Expr::value(received_at))
            .filter(agent_exec_task::Column::Id.eq(row.id))
            .filter(agent_exec_task::Column::Status.is_in([
                STATUS_DISPATCHING,
                STATUS_RUNNING,
                STATUS_UNKNOWN,
            ]))
            .exec(&self.db)
            .await
            .map_err(|e| internal(format!("finalize agent execution: {e}")))?;
        if changed.rows_affected == 1
            && let Some(alias) =
                desk_diagnose_core::model_observability::ObservationAlias::command_work(
                    &row.id.to_string(),
                )
        {
            desk_diagnose_core::model_observability::operations::command_completion(
                alias,
                received_at.timestamp_millis(),
                disposition,
                crate::model_metrics::runtime::submit,
            );
        }
        self.find_by_generation(execution_generation).await
    }

    pub async fn find(
        &self,
        exec_request_id: &str,
        execution_generation: &str,
    ) -> Result<Option<agent_exec_task::Model>, AgentError> {
        agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ExecRequestId.eq(exec_request_id))
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .one(&self.db)
            .await
            .map_err(|e| internal(format!("load agent execution task: {e}")))
    }

    pub async fn find_by_generation(
        &self,
        execution_generation: &str,
    ) -> Result<Option<agent_exec_task::Model>, AgentError> {
        agent_exec_task::Entity::find()
            .filter(agent_exec_task::Column::ExecutionGeneration.eq(execution_generation))
            .one(&self.db)
            .await
            .map_err(|e| internal(format!("load agent execution generation: {e}")))
    }

    /// Mark a delivery consumed while its task still has `status`. A snapshot
    /// whose task has since settled differently consumes nothing, so the
    /// newer result is delivered on its own.
    pub async fn consume_event(&self, event_id: &str, status: &str) -> Result<(), AgentError> {
        agent_exec_task::Entity::update_many()
            .col_expr(
                agent_exec_task::Column::DeliveryState,
                Expr::value(DELIVERY_CONSUMED),
            )
            .col_expr(
                agent_exec_task::Column::UpdatedAt,
                Expr::value(desk_agent_data_store::datetime::utc_now()),
            )
            .filter(agent_exec_task::Column::EventId.eq(event_id))
            .filter(agent_exec_task::Column::Status.eq(status))
            .filter(
                agent_exec_task::Column::DeliveryState
                    .is_in([DELIVERY_PENDING, DELIVERY_PUBLISHED]),
            )
            .exec(&self.db)
            .await
            .map(|_| ())
            .map_err(|e| internal(format!("consume agent execution delivery: {e}")))
    }

    fn pending_deliveries() -> sea_orm::Select<agent_exec_task::Entity> {
        agent_exec_task::Entity::find()
            .filter(
                agent_exec_task::Column::DeliveryState
                    .is_in([DELIVERY_PENDING, DELIVERY_PUBLISHED]),
            )
            .filter(agent_exec_task::Column::Status.is_in([STATUS_DONE, STATUS_UNKNOWN]))
    }

    /// One round over every pending delivery up to the highest id present when
    /// the round starts, a page at a time. A result held back by a long wait
    /// does not hide later rows, rows added during the round wait for the
    /// next one, and one row's error does not end the round.
    pub(crate) async fn publish_once(&self) -> Result<(), AgentError> {
        let sessions = SignalAgentSessionStore::new(self.db.clone());
        let Some(ceiling) = Self::pending_deliveries()
            .order_by_desc(agent_exec_task::Column::Id)
            .one(&self.db.read())
            .await
            .map_err(|e| internal(format!("load pending agent execution deliveries: {e}")))?
            .map(|task| task.id)
        else {
            return Ok(());
        };
        let mut after = 0;
        loop {
            let page = Self::pending_deliveries()
                .filter(agent_exec_task::Column::Id.gt(after))
                .filter(agent_exec_task::Column::Id.lte(ceiling))
                .order_by_asc(agent_exec_task::Column::Id)
                .limit(PUBLISH_PAGE)
                .all(&self.db.read())
                .await
                .map_err(|e| internal(format!("load pending agent execution deliveries: {e}")))?;
            let Some(last) = page.last().map(|task| task.id) else {
                return Ok(());
            };
            for task in page {
                let published =
                    desk_diagnose_core::future::boxed(|| self.publish_task(&sessions, task)).await;
                if let Err(error) = published {
                    log::warn!("[agent-exec] completion delivery failed: {}", error.message);
                }
            }
            after = last;
        }
    }

    async fn publish_task(
        &self,
        sessions: &SignalAgentSessionStore,
        task: agent_exec_task::Model,
    ) -> Result<(), AgentError> {
        {
            let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
            if task.delivery_state == DELIVERY_PUBLISHED {
                if task.status == STATUS_UNKNOWN
                    || self.follow_up_completion(sessions, &task, &now).await?
                {
                    self.consume_event(&task.event_id, &task.status).await?;
                }
                return Ok(());
            }
            let outcome = if task.status == STATUS_UNKNOWN {
                sessions
                    .mark_execution_unknown(
                        &task.conversation_id,
                        &task.execution_generation,
                        &task.tool_call_id,
                        task.run_mode == RUN_MODE_BACKGROUND,
                        &now,
                    )
                    .await?
            } else {
                let (envelope, input, metadata) = if let Some(CommandResult {
                    receipt,
                    input,
                    output,
                }) =
                    Self::command_result_with_input_on(&self.db, &task).await?
                {
                    use crate::capability_grant_store::{
                        CapabilityDispatchCompletion, CapabilityDispatchOutcome,
                        SignalCapabilityGrantStore,
                    };
                    // This settles receipt delivery, not the command's exit
                    // status: an authenticated timeout is also a final result.
                    let completion = CapabilityDispatchCompletion {
                        dispatch_id: task.execution_generation.clone(),
                        call_id: task.exec_request_id.clone(),
                        generation: 1,
                        outcome: CapabilityDispatchOutcome::Succeeded,
                        result_digest_sha256: receipt.result_sha256.clone(),
                    };
                    SignalCapabilityGrantStore::new(self.db.clone())
                        .record_dispatch_completion(
                            &completion,
                            jiff::Timestamp::now().as_millisecond() as u64,
                        )
                        .await
                        .map_err(|_| {
                            internal("command completion authority could not be settled")
                        })?;
                    (
                        Some(receipt.envelope),
                        Some(input),
                        output.delivery(command_failed(&task)),
                    )
                } else {
                    (
                        None,
                        None,
                        desk_diagnose_core::seam::ToolDelivery {
                            failed: command_failed(&task),
                            ..Default::default()
                        },
                    )
                };
                sessions
                    .deliver_work_completion_with_envelope(
                        &task.conversation_id,
                        task.id,
                        desk_diagnose_core::session::WorkKind::AgentExec,
                        &task.event_id,
                        &task.execution_generation,
                        &task.tool_call_id,
                        &task.exec_request_id,
                        task.result_text.as_deref().unwrap_or("execution completed"),
                        envelope,
                        output_format(&task),
                        metadata,
                        input,
                        &now,
                    )
                    .await?
            };
            if matches!(outcome, EventAppend::Appended | EventAppend::AlreadyPresent) {
                agent_exec_task::Entity::update_many()
                    .col_expr(
                        agent_exec_task::Column::DeliveryState,
                        Expr::value(DELIVERY_PUBLISHED),
                    )
                    .filter(agent_exec_task::Column::Id.eq(task.id))
                    .filter(agent_exec_task::Column::Status.eq(&task.status))
                    .filter(agent_exec_task::Column::DeliveryState.eq(DELIVERY_PENDING))
                    .exec(&self.db)
                    .await
                    .map_err(|error| internal(format!("publish execution receipt: {error}")))?;
                if task.status == STATUS_UNKNOWN
                    || self.follow_up_completion(sessions, &task, &now).await?
                {
                    self.consume_event(&task.event_id, &task.status).await?;
                }
            }
        }
        Ok(())
    }

    /// Run the completion-triggered, read-only model turn before consuming the
    /// durable delivery. Returning `false` leaves the task pending for the next
    /// publisher tick (a live user turn owns the conversation, or a transient
    /// model error still has retry budget).
    fn follow_up_completion<'a>(
        &'a self,
        sessions: &'a SignalAgentSessionStore,
        task: &'a agent_exec_task::Model,
        now: &'a str,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<bool, AgentError>> + 'a>> {
        desk_diagnose_core::future::boxed(move || {
            self.follow_up_completion_inner(sessions, task, now)
        })
    }

    async fn follow_up_completion_inner(
        &self,
        sessions: &SignalAgentSessionStore,
        task: &agent_exec_task::Model,
        now: &str,
    ) -> Result<bool, AgentError> {
        let policy = crate::automation_policy::read(&self.db).await;
        let limit = policy.max_auto_turns_per_chain;

        let Some(session) = sessions
            .pending_auto_trigger(&task.conversation_id, &task.event_id)
            .await?
        else {
            // The foreground path already reacted to this result, or a prior
            // automatic turn drained it before the publisher was interrupted.
            return Ok(true);
        };
        let Some(pending) = session
            .pending_auto_triggers
            .iter()
            .find(|pending| pending.event_id == task.event_id)
        else {
            return Ok(true);
        };
        // Automatic follow-up is off: drop the trigger; the result stays written.
        if !policy.auto_trigger_enabled {
            return Ok(!matches!(
                sessions
                    .prune_auto_trigger(&task.conversation_id, &task.event_id, now, None)
                    .await?,
                EventAppend::Busy
            ));
        }
        let terminal_child = crate::agent_subagent_store::check_child_action_on(&self.db, &session)
            .await
            .map(|current| !current)
            .map_err(|_| internal("child completion control changed"))?;
        if session.main_stopped || terminal_child {
            return Ok(!matches!(
                sessions
                    .prune_auto_trigger(&task.conversation_id, &task.event_id, now, None)
                    .await?,
                EventAppend::Busy
            ));
        }
        if pending.chain_id == session.chain_id
            && desk_agent_data_store::main_request::awaiting_owner_turn(&session)
        {
            return Ok(false);
        }
        if !session.has_admitted_personal_input() {
            let action = desk_diagnose_core::session::ActionIdentity::agent_exec(
                task.id,
                &task.exec_request_id,
                &task.execution_generation,
            );
            if let Some(goal) = crate::goal_work::owner_on(&self.db, &session, &action)
                .await
                .map_err(|error| internal(format!("load completion source: {error}")))?
            {
                if !goal.state.is_terminal() {
                    return Ok(false);
                }
                return Ok(!matches!(
                    sessions
                        .prune_auto_trigger(&task.conversation_id, &task.event_id, now, None)
                        .await?,
                    EventAppend::Busy
                ));
            }
            // An unrelated result cannot create a second planner alongside a goal.
            if crate::agent_goal_store::load_for_subject(
                &self.db,
                &task.conversation_id,
                &session.actor_id,
                &session.device_id,
            )
            .await
            .map_err(|error| internal(format!("load active goal: {error}")))?
            .is_some()
            {
                return Ok(false);
            }
        }
        if session.agent_role.subagent().is_some()
            && !crate::agent_subagent_store::check_child_action_on(&self.db, &session)
                .await
                .map_err(|_| internal("child completion source changed"))?
        {
            return Ok(false);
        }
        let expired = session
            .scope_snapshot
            .expires_at
            .as_ref()
            .is_some_and(|raw| {
                desk_utils::datetime::parse_rfc3339(raw)
                    .map(desk_agent_data_store::datetime::to_database)
                    .map(|deadline| deadline < desk_agent_data_store::datetime::utc_now())
                    .unwrap_or(true)
            });
        if !pending.is_current(&session) || session.automation_turns_used >= limit || expired {
            return Ok(!matches!(
                sessions
                    .prune_auto_trigger(
                        &task.conversation_id,
                        &task.event_id,
                        now,
                        (!expired).then_some(limit)
                    )
                    .await?,
                EventAppend::Busy
            ));
        }

        match crate::agent_runtime::resume_completion_turn(
            self.db.clone(),
            session,
            desk_diagnose_core::session::WorkKind::AgentExec,
            task.event_id.clone(),
        )
        .await
        {
            Ok(desk_diagnose_core::agent_loop::LoopOutcome::TurnBusy) => Ok(false),
            Ok(outcome) => {
                log::info!(
                    "[agent-exec] automatic completion follow-up settled \
                     conversation={} event={} outcome={outcome:?}",
                    task.conversation_id,
                    task.event_id
                );
                // Answer/tool-use reactions drain the trigger themselves. A
                // truncated or circuit-broken turn deliberately leaves it; this
                // attempt already spent its bounded automation budget, so remove
                // the entry instead of redialing the same completion immediately.
                if sessions
                    .pending_auto_trigger(&task.conversation_id, &task.event_id)
                    .await?
                    .is_some()
                {
                    return Ok(!matches!(
                        sessions
                            .prune_auto_trigger(
                                &task.conversation_id,
                                &task.event_id,
                                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                                None,
                            )
                            .await?,
                        EventAppend::Busy
                    ));
                }
                Ok(true)
            }
            Err(error) => {
                log::warn!(
                    "[agent-exec] automatic completion follow-up failed \
                     conversation={} event={}: {}",
                    task.conversation_id,
                    task.event_id,
                    error.message
                );
                let exhausted = sessions
                    .pending_auto_trigger(&task.conversation_id, &task.event_id)
                    .await?
                    .is_some_and(|latest| latest.automation_turns_used >= limit);
                if exhausted || !error.retryable {
                    Ok(!matches!(
                        sessions
                            .prune_auto_trigger(
                                &task.conversation_id,
                                &task.event_id,
                                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                                exhausted.then_some(limit),
                            )
                            .await?,
                        EventAppend::Busy
                    ))
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// Start the crash-replayable completion publisher after schema initialization
/// has made the task table available. The database is authoritative; this loop
/// is only a delivery worker and can restart freely.
pub fn start_completion_publisher(db: DatabaseConnection) {
    // The auto-follow-up model seam uses `awc` and is intentionally `!Send`;
    // portable Signal runs on Actix's local arbiter, so keep the publisher there.
    actix_web::rt::spawn(async move {
        let store = SignalAgentExecStore::new(db);
        loop {
            if let Err(error) = store.publish_once().await {
                log::warn!(
                    "[agent-exec] completion publisher failed: {}",
                    error.message
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use desk_agent_protocol::AgentScope;
    use desk_diagnose_core::seam::{ClaimTurnParams, SessionSeam};
    use desk_diagnose_core::session::{ExecutionState, TriggerOrigin, TurnState};

    use super::*;

    async fn store() -> SignalAgentExecStore {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        SignalAgentExecStore::new(db)
    }

    #[test]
    fn cancelled_execution_is_preserved_for_the_automatic_follow_up() {
        let disposition = EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::Cancelled,
                message: "the command was cancelled and its process tree reclaimed".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        };

        assert_eq!(
            disposition_text(&disposition).as_deref(),
            Some("execution failed: the command was cancelled and its process tree reclaimed")
        );
    }

    /// The device broadcasts every result to all of its configured centrals, so
    /// a central also receives results of commands another central dispatched.
    /// A result for a generation this signal never issued is ignored and leaves
    /// no row behind.
    #[tokio::test]
    async fn a_result_for_a_command_another_central_issued_is_ignored() {
        let store = store().await;
        let disposition = EdgeExecDisposition::RejectedBeforeDispatch {
            error: EdgeExecDisposition::safe_error(
                AgentErrorKind::PermissionDenied,
                "policy changed",
                false,
            ),
        };

        assert!(
            store
                .finalize("edge-a", "foreign-generation", &disposition)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.unsettled(0, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn result_is_source_bound_and_persisted_before_delivery() {
        let store = store().await;
        store
            .create(
                "task-1",
                "generation-1",
                "conversation-1",
                "call-1",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )
            .await
            .unwrap();
        store.mark_running("generation-1").await.unwrap();
        let disposition = EdgeExecDisposition::RejectedBeforeDispatch {
            error: EdgeExecDisposition::safe_error(
                AgentErrorKind::PermissionDenied,
                "policy changed",
                false,
            ),
        };

        assert!(
            store
                .finalize("edge-b", "generation-1", &disposition)
                .await
                .unwrap()
                .is_none()
        );
        let running = store.find("task-1", "generation-1").await.unwrap().unwrap();
        assert_eq!(running.status, STATUS_RUNNING);

        let done = store
            .finalize("edge-a", "generation-1", &disposition)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, STATUS_DONE);
        assert_eq!(done.delivery_state, DELIVERY_PENDING);
        assert_eq!(
            done.result_text.as_deref(),
            Some("execution did not complete: policy changed")
        );
    }

    async fn dispatched(
        store: &SignalAgentExecStore,
        generation: &str,
        run_mode: ExecRunMode,
        deadline_minutes: i64,
    ) -> agent_exec_task::Model {
        let row = store
            .create(
                &format!("task-{generation}"),
                generation,
                "conversation",
                "call",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(deadline_minutes),
                    ),
            )
            .await
            .unwrap();
        let mut active: agent_exec_task::ActiveModel = row.into();
        active.run_mode = Set(run_mode_value(run_mode).into());
        active.update(&store.db).await.unwrap()
    }

    fn unknown() -> EdgeExecDisposition {
        EdgeExecDisposition::ExecutionStateUnknown {
            reason: "the host connection closed before returning a result".into(),
        }
    }

    fn executed(message: &str) -> EdgeExecDisposition {
        EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::Cancelled,
                message: message.into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        }
    }

    /// An unknown answer settles a foreground command, but never a background
    /// one: it stays as it is until its dispatch deadline passes without run
    /// evidence. Run evidence ends that deadline; neither unknown nor run
    /// evidence revives a task once it is unknown, and its real result still
    /// settles it.
    #[tokio::test]
    async fn a_background_task_becomes_unknown_only_through_its_dispatch_deadline() {
        let store = store().await;
        let foreground = dispatched(&store, "foreground", ExecRunMode::Foreground, 5).await;
        let settled = store
            .finalize("edge-a", &foreground.execution_generation, &unknown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, STATUS_UNKNOWN);

        let confirmed = dispatched(&store, "confirmed", ExecRunMode::Background, 5).await;
        let kept = store
            .finalize("edge-a", "confirmed", &unknown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.status, STATUS_DISPATCHING);
        assert_eq!(kept.delivery_state, confirmed.delivery_state);
        assert!(store.confirm_background_running("confirmed").await.unwrap());
        assert!(!store.confirm_background_running("confirmed").await.unwrap());
        let running = store
            .find_by_generation("confirmed")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.status, STATUS_RUNNING);
        assert_eq!(running.deadline, None);
        let far = desk_agent_data_store::datetime::utc_now()
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(
                72,
            ));
        assert!(
            !store
                .expire_unconfirmed_background("confirmed", far)
                .await
                .unwrap()
        );

        dispatched(&store, "unconfirmed", ExecRunMode::Background, 5).await;
        let now = desk_agent_data_store::datetime::utc_now();
        assert!(
            !store
                .expire_unconfirmed_background("unconfirmed", now)
                .await
                .unwrap()
        );
        assert!(
            store
                .expire_unconfirmed_background("unconfirmed", far)
                .await
                .unwrap()
        );
        assert!(
            !store
                .expire_unconfirmed_background("unconfirmed", far)
                .await
                .unwrap()
        );
        let expired = store
            .find_by_generation("unconfirmed")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(expired.status, STATUS_UNKNOWN);
        assert_eq!(expired.delivery_state, DELIVERY_PENDING);
        assert!(
            !store
                .confirm_background_running("unconfirmed")
                .await
                .unwrap()
        );
        let late = store
            .finalize("edge-a", "unconfirmed", &executed("stopped"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late.status, STATUS_DONE);
        // A foreground command never has a deadline cleared or expired here.
        assert!(
            !store
                .confirm_background_running("foreground")
                .await
                .unwrap()
        );
    }

    /// A delivery taken from an `unknown` snapshot consumes nothing once the
    /// real result settled the same row, so that result is delivered on its
    /// own; consuming under the current status still works.
    #[tokio::test]
    async fn a_stale_delivery_snapshot_consumes_nothing() {
        let store = store().await;
        dispatched(&store, "raced", ExecRunMode::Background, -1).await;
        assert!(
            store
                .expire_unconfirmed_background("raced", desk_agent_data_store::datetime::utc_now())
                .await
                .unwrap()
        );
        let snapshot = store.find_by_generation("raced").await.unwrap().unwrap();
        assert_eq!(snapshot.status, STATUS_UNKNOWN);
        store
            .finalize("edge-a", "raced", &executed("exited"))
            .await
            .unwrap();
        store
            .consume_event(&snapshot.event_id, &snapshot.status)
            .await
            .unwrap();
        let current = store.find_by_generation("raced").await.unwrap().unwrap();
        assert_eq!(current.status, STATUS_DONE);
        assert_eq!(current.delivery_state, DELIVERY_PENDING);
        store
            .consume_event(&current.event_id, &current.status)
            .await
            .unwrap();
        assert_eq!(
            store
                .find_by_generation("raced")
                .await
                .unwrap()
                .unwrap()
                .delivery_state,
            DELIVERY_CONSUMED
        );
    }

    #[tokio::test]
    async fn foreground_ack_consumes_the_stable_delivery() {
        let store = store().await;
        let task = store
            .create(
                "task-2",
                "generation-2",
                "conversation-2",
                "call-2",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )
            .await
            .unwrap();

        store
            .consume_event(&task.event_id, &task.status)
            .await
            .unwrap();
        let consumed = store.find("task-2", "generation-2").await.unwrap().unwrap();
        assert_eq!(consumed.delivery_state, DELIVERY_CONSUMED);
    }

    #[tokio::test]
    async fn publisher_queues_follow_up_and_prunes_an_expired_chain() {
        let store = store().await;
        let sessions = SignalAgentSessionStore::new(store.db.clone());
        let mut session = sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: "conversation-expired".into(),
                actor_id: "1".into(),
                device_id: "device-1".into(),
                policy_revision: 0,
                current_pdp_scope: AgentScope {
                    granted: vec![],
                    expires_at: Some("2020-01-01T00:00:00Z".into()),
                    policy_name: None,
                },
                turn_id: "turn-1".into(),
                request_id: Some("request-1".into()),
                connection_id: Some("browser-1".into()),
                trigger_origin: TriggerOrigin::User,
                now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            })
            .await
            .unwrap();
        session.execution_state = ExecutionState::Executing {
            action: desk_diagnose_core::session::ActionIdentity::agent_exec(
                1,
                "task-expired",
                "generation-expired",
            ),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        sessions.save(&mut session).await.unwrap();

        let task = store
            .create(
                "task-expired",
                "generation-expired",
                "conversation-expired",
                "call-expired",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )
            .await
            .unwrap();
        store.mark_running("generation-expired").await.unwrap();
        store
            .finalize(
                "edge-a",
                "generation-expired",
                &EdgeExecDisposition::RejectedBeforeDispatch {
                    error: EdgeExecDisposition::safe_error(
                        AgentErrorKind::Timeout,
                        "timed out",
                        true,
                    ),
                },
            )
            .await
            .unwrap();

        store.publish_once().await.unwrap();

        let delivered = store
            .find("task-expired", "generation-expired")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.event_id, task.event_id);
        assert_eq!(delivered.delivery_state, DELIVERY_CONSUMED);
        let persisted = sessions
            .read_snapshot("conversation-expired")
            .await
            .unwrap()
            .unwrap();
        assert!(
            persisted
                .messages
                .iter()
                .any(|message| message.message_id == task.event_id)
        );
        assert!(
            sessions
                .pending_auto_trigger("conversation-expired", &task.event_id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A trigger written while automatic follow-up was on is pruned at the
    /// publisher's follow-up once it is off: the result stays, the delivery is
    /// consumed and no follow-up turn is claimed.
    #[tokio::test]
    async fn publisher_prunes_a_written_trigger_when_follow_up_is_off() {
        let store = store().await;
        let sessions = SignalAgentSessionStore::new(store.db.clone());
        let mut session = sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: "conversation-off".into(),
                actor_id: "1".into(),
                device_id: "device-1".into(),
                policy_revision: 0,
                current_pdp_scope: AgentScope {
                    granted: vec![],
                    expires_at: None,
                    policy_name: None,
                },
                turn_id: "turn-1".into(),
                request_id: Some("request-1".into()),
                connection_id: Some("browser-1".into()),
                trigger_origin: TriggerOrigin::User,
                now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            })
            .await
            .unwrap();
        session.execution_state = ExecutionState::Executing {
            action: desk_diagnose_core::session::ActionIdentity::agent_exec(
                1,
                "task-off",
                "generation-off",
            ),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        // The chain spent its budget: with the switch on, the publisher would
        // drop the trigger with a limit notice; off, it drops it silently.
        session.automation_turns_used = 20;
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        sessions.save(&mut session).await.unwrap();
        store
            .create(
                "task-off",
                "generation-off",
                "conversation-off",
                "call-off",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )
            .await
            .unwrap();
        store.mark_running("generation-off").await.unwrap();
        let task = store
            .finalize("edge-a", "generation-off", &executed("finished"))
            .await
            .unwrap()
            .unwrap();
        // Written while the switch is on: the result carries a trigger.
        assert_eq!(
            sessions
                .deliver_work_completion_with_envelope(
                    "conversation-off",
                    task.id,
                    desk_diagnose_core::session::WorkKind::AgentExec,
                    &task.event_id,
                    &task.execution_generation,
                    &task.tool_call_id,
                    &task.exec_request_id,
                    task.result_text.as_deref().unwrap(),
                    None,
                    desk_diagnose_core::seam::ToolOutputFormat::Text,
                    Default::default(),
                    None,
                    &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                )
                .await
                .unwrap(),
            EventAppend::Appended
        );
        let before = sessions
            .pending_auto_trigger("conversation-off", &task.event_id)
            .await
            .unwrap()
            .expect("a trigger while the switch is on");

        crate::automation_policy::set_auto_trigger_for_test(&store.db, false).await;
        store.publish_once().await.unwrap();

        assert_eq!(
            store
                .find("task-off", "generation-off")
                .await
                .unwrap()
                .unwrap()
                .delivery_state,
            DELIVERY_CONSUMED
        );
        assert!(
            sessions
                .pending_auto_trigger("conversation-off", &task.event_id)
                .await
                .unwrap()
                .is_none()
        );
        let row = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq("conversation-off"))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let after =
            desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                .unwrap();
        assert!(
            after
                .conversation
                .iter()
                .any(|message| message.message_id == task.event_id)
        );
        assert_eq!(after.trigger_origin, before.trigger_origin);
        assert_eq!(after.automation_turns_used, before.automation_turns_used);
        assert_eq!(after.conversation.len(), before.conversation.len());
        // No limit notice: the trigger was dropped by the switch, not the budget.
        assert_eq!(after.context_notices, before.context_notices);
    }

    /// Finish a command of `conversation` with a terminal result.
    async fn finished(store: &SignalAgentExecStore, conversation: &str) -> agent_exec_task::Model {
        let generation = format!("generation-{conversation}");
        store
            .create(
                &format!("task-{conversation}"),
                &generation,
                conversation,
                "call",
                "edge-a",
                "device-1",
                desk_agent_data_store::datetime::utc_now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(1),
                    ),
            )
            .await
            .unwrap();
        store.mark_running(&generation).await.unwrap();
        store
            .finalize(
                "edge-a",
                &generation,
                &EdgeExecDisposition::RejectedBeforeDispatch {
                    error: EdgeExecDisposition::safe_error(
                        AgentErrorKind::Timeout,
                        "timed out",
                        true,
                    ),
                },
            )
            .await
            .unwrap()
            .unwrap()
    }

    async fn running_session(sessions: &SignalAgentSessionStore, conversation: &str) {
        sessions
            .claim_turn(ClaimTurnParams {
                conversation_id: conversation.into(),
                actor_id: "1".into(),
                device_id: "device-1".into(),
                policy_revision: 0,
                current_pdp_scope: AgentScope {
                    granted: vec![],
                    expires_at: None,
                    policy_name: None,
                },
                turn_id: format!("turn-{conversation}"),
                request_id: None,
                connection_id: None,
                trigger_origin: TriggerOrigin::User,
                now: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            })
            .await
            .unwrap();
    }

    /// Results held back by long-running turns, more than a page of them, and
    /// a row that fails do not keep a later conversation's result waiting.
    #[tokio::test]
    async fn held_back_and_failing_rows_do_not_starve_later_results() {
        let store = store().await;
        let sessions = SignalAgentSessionStore::new(store.db.clone());
        // A broken conversation fails its delivery.
        let broken = finished(&store, "broken").await;
        crate::entity::agent_session::ActiveModel {
            conversation_id: sea_orm::Set("broken".into()),
            actor_id: sea_orm::Set("1".into()),
            device_id: sea_orm::Set("device-1".into()),
            state_json: sea_orm::Set("{".into()),
            version: sea_orm::Set(0),
            lease_token: sea_orm::Set(0),
            created_at: sea_orm::Set(desk_agent_data_store::datetime::utc_now()),
            updated_at: sea_orm::Set(desk_agent_data_store::datetime::utc_now()),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        let mut held = Vec::new();
        for index in 0..(PUBLISH_PAGE + 1) {
            let conversation = format!("busy-{index}");
            running_session(&sessions, &conversation).await;
            held.push(finished(&store, &conversation).await);
        }
        let later = finished(&store, "later").await;

        store.publish_once().await.unwrap();

        let state = |task: &agent_exec_task::Model| {
            let (id, generation) = (
                task.exec_request_id.clone(),
                task.execution_generation.clone(),
            );
            let store = store.clone();
            async move {
                store
                    .find(&id, &generation)
                    .await
                    .unwrap()
                    .unwrap()
                    .delivery_state
            }
        };
        assert_ne!(state(&later).await, DELIVERY_PENDING);
        assert_eq!(state(&broken).await, DELIVERY_PENDING);
        for task in &held {
            assert_eq!(state(task).await, DELIVERY_PENDING);
        }
    }

    #[tokio::test]
    async fn mark_unsent_only_settles_dispatching_tasks() {
        let store = store().await;
        let now = desk_agent_data_store::datetime::utc_now();
        for (exec_gen, status) in [
            ("gen-dispatching", STATUS_DISPATCHING),
            ("gen-running", STATUS_RUNNING),
            ("gen-done", STATUS_DONE),
        ] {
            agent_exec_task::ActiveModel {
                exec_request_id: sea_orm::Set(format!("req-{exec_gen}")),
                execution_generation: sea_orm::Set(exec_gen.into()),
                conversation_id: sea_orm::Set("conv-1".into()),
                tool_call_id: sea_orm::Set(format!("call-{exec_gen}")),
                target_connection_id: sea_orm::Set("conn-1".into()),
                target_device_id: sea_orm::Set("device-1".into()),
                status: sea_orm::Set(status.into()),
                event_id: sea_orm::Set(format!("evt-{exec_gen}")),
                delivery_state: sea_orm::Set(DELIVERY_PENDING.into()),
                created_at: sea_orm::Set(now),
                updated_at: sea_orm::Set(now),
                ..Default::default()
            }
            .insert(&store.db)
            .await
            .unwrap();
            store.mark_unsent(exec_gen).await.unwrap();
        }
        let dispatching = store
            .find("req-gen-dispatching", "gen-dispatching")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dispatching.status, STATUS_DONE);
        assert_eq!(dispatching.delivery_state, DELIVERY_CONSUMED);
        let running = store
            .find("req-gen-running", "gen-running")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.status, STATUS_RUNNING);
        assert_eq!(running.delivery_state, DELIVERY_PENDING);
        let done = store
            .find("req-gen-done", "gen-done")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.status, STATUS_DONE);
        assert_eq!(done.delivery_state, DELIVERY_PENDING);
    }
}
