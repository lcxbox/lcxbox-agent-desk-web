//! Original Computer Action observations and terminal receipts on existing work.

use super::computer_binding::{ComputerBinding, original_on, validate_binding};
use super::*;
use crate::config::connection::DatabaseTransaction;
use crate::remote_tool_edge::completion::{Projection, project_at};
use desk_agent_protocol::computer_use::ComputerActionCompleted;
use desk_diagnose_core::{
    action_result::ActionResultReceipt,
    seam::{ExecOutcome, ToolRunOutput, WaitOutcome},
    session::{ActionIdentity, WorkKind},
};
use sea_orm::QuerySelect;

mod history;
mod task_history;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    native: ComputerActionCompleted,
    observed_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    observation: Observation,
    projection: Projection,
    receipt: ActionResultReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u16,
    unknown: Option<Observation>,
    terminal: Option<Terminal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionObservation {
    Stored,
    Unknown,
    Duplicate,
    InlineOrLegacy,
    Stale,
}

struct CompletionReport {
    observation: CompletionObservation,
    operations: Option<OperationReport>,
}

struct OperationReport {
    work_id: i64,
    steps: usize,
    dispatched_at_ms: i64,
    received_at_ms: i64,
    batch: Option<desk_diagnose_core::application_batch::BatchExecutionObservation>,
}

impl From<CompletionObservation> for CompletionReport {
    fn from(observation: CompletionObservation) -> Self {
        Self {
            observation,
            operations: None,
        }
    }
}

impl CompletionReport {
    fn submit(&self, native: &ComputerActionCompleted) {
        if let Some(operation) = &self.operations
            && let Some(alias) =
                desk_diagnose_core::model_observability::ObservationAlias::provider_work(
                    &operation.work_id.to_string(),
                )
        {
            desk_diagnose_core::model_observability::operations::provider_completion(
                alias,
                operation.steps,
                operation.dispatched_at_ms,
                operation.received_at_ms,
                native,
                operation.batch,
                crate::model_metrics::runtime::submit,
            );
        }
    }
}

pub(crate) struct OriginalResult {
    pub work: agent_action_item::Model,
    pub original_call_id: String,
    pub output: ToolRunOutput,
    pub receipt: ActionResultReceipt,
    pub outcome: CapabilityDispatchOutcome,
    pub native_result: desk_agent_protocol::computer_use::ComputerActionResultClass,
}

impl OriginalResult {
    pub(crate) fn into_exec(self) -> ExecOutcome {
        let event_id = Some(self.work.completion_event_id);
        let data_envelope = Some(self.receipt.envelope);
        match self.outcome {
            CapabilityDispatchOutcome::Succeeded => ExecOutcome::Executed {
                output: self.output,
                event_id,
                data_envelope,
            },
            CapabilityDispatchOutcome::Failed => ExecOutcome::Failed {
                output: self.output,
                event_id,
                data_envelope,
            },
        }
    }

    pub(crate) fn into_wait(self) -> WaitOutcome {
        match self.outcome {
            CapabilityDispatchOutcome::Succeeded => WaitOutcome::CompletedWithReceipt {
                action: self.receipt.action,
                original_call_id: self.original_call_id,
                output: self.output,
                event_id: self.work.completion_event_id,
                data_envelope: self.receipt.envelope,
            },
            CapabilityDispatchOutcome::Failed => WaitOutcome::FailedWithReceipt {
                action: self.receipt.action,
                original_call_id: self.original_call_id,
                output: self.output,
                event_id: self.work.completion_event_id,
                data_envelope: self.receipt.envelope,
            },
        }
    }
}

fn invalid() -> DbErr {
    DbErr::Custom("invalid original Computer Action completion".into())
}

fn identity(
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> ActionIdentity {
    ActionIdentity::new(
        work.id,
        &payload.call_id,
        &payload.dispatch_id,
        WorkKind::ComputerAction,
    )
}

fn binding(
    outbox: &agent_capability_dispatch_outbox::Model,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> Result<Box<ComputerBinding>, DbErr> {
    let value: Box<ComputerBinding> = serde_json::from_str(
        outbox
            .computer_binding_json
            .as_deref()
            .ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    validate_binding(&value, outbox, work, payload)?;
    if work.completion_event_id
        != desk_diagnose_core::native_ids::capability_completion(&payload.call_id)
        || !matches!(
            work.completion_delivery_state.as_str(),
            "pending" | "published" | "consumed"
        )
    {
        return Err(invalid());
    }
    Ok(value)
}

fn project_on(
    binding: &ComputerBinding,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
    observation: &Observation,
) -> Result<Option<Projection>, DbErr> {
    project_at(
        &binding.plan,
        &payload.tool_name,
        &work.conversation_id,
        &payload.canonical_input_json,
        &observation.native,
        observation.observed_at_unix_ms,
    )
    .map(|p| p.projection)
    .map_err(|_| invalid())
}

fn decode(
    outbox: &agent_capability_dispatch_outbox::Model,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
    binding: &ComputerBinding,
) -> Result<Record, DbErr> {
    if work.result_schema_version != Some(2) {
        return Err(invalid());
    }
    let json = work.result_json.as_deref().ok_or_else(invalid)?;
    if json.len() > 512 * 1024 {
        return Err(invalid());
    }
    let record: Record = serde_json::from_str(json).map_err(|_| invalid())?;
    if record.schema_version != 2 {
        return Err(invalid());
    }
    if let Some(unknown) = &record.unknown
        && (unknown.observed_at_unix_ms == 0
            || project_on(binding, work, payload, unknown)?.is_some())
    {
        return Err(invalid());
    }
    if let Some(terminal) = &record.terminal {
        if terminal.observation.observed_at_unix_ms == 0
            || outbox.state != DISPATCH_OUTBOX_COMPLETED
            || work.status
                != match terminal.projection.outcome {
                    CapabilityDispatchOutcome::Succeeded => CAPABILITY_WORK_SUCCEEDED,
                    CapabilityDispatchOutcome::Failed => CAPABILITY_WORK_FAILED,
                }
            || project_on(binding, work, payload, &terminal.observation)?.as_ref()
                != Some(&terminal.projection)
        {
            return Err(invalid());
        }
        let output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: terminal.receipt.directory_registration,
            authorization: None,
            format: desk_diagnose_core::seam::ToolOutputFormat::Json,
            content: terminal.projection.content.clone(),
            image_data_url: None,
            document_preview: None,
        };
        terminal
            .receipt
            .validate_for(&binding.origin, identity(work, payload), 1, &output)
            .map_err(|_| invalid())?;
        if terminal.receipt.received_at_unix_ms != terminal.observation.observed_at_unix_ms {
            return Err(invalid());
        }
    } else if record.unknown.is_none()
        || work.status != CAPABILITY_WORK_OUTCOME_UNKNOWN
        || outbox.state != DISPATCH_OUTBOX_OUTCOME_UNKNOWN
    {
        return Err(invalid());
    }
    Ok(record)
}

pub(super) fn terminal_result(
    outbox: &agent_capability_dispatch_outbox::Model,
    work: agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> Result<Option<OriginalResult>, DbErr> {
    let binding = binding(outbox, &work, payload)?;
    if work.result_json.is_none() {
        return Ok(None);
    }
    let Some(terminal) = decode(outbox, &work, payload, &binding)?.terminal else {
        return Ok(None);
    };
    Ok(Some(OriginalResult {
        work,
        original_call_id: binding.origin.tool_call_id.clone(),
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: terminal.receipt.directory_registration,
            authorization: payload.authorization,
            format: desk_diagnose_core::seam::ToolOutputFormat::Json,
            content: terminal.projection.content,
            image_data_url: None,
            document_preview: None,
        },
        receipt: terminal.receipt,
        outcome: terminal.projection.outcome,
        native_result: terminal.observation.native.result,
    }))
}

impl SignalCapabilityGrantStore {
    /// Uses the caller's source/control transaction. Reading original facts never
    /// consumes delivery, reserves a grant or opens a nested SQLite writer.
    pub(crate) async fn computer_facts_on<
        C: sea_orm::ConnectionTrait + crate::config::ConfigConnection,
    >(
        txn: &C,
        generation: &str,
    ) -> Result<
        (
            agent_action_item::Model,
            desk_diagnose_core::action_result::ActionResultOrigin,
            Option<OriginalResult>,
        ),
        DbErr,
    > {
        let computer_original = original_on(txn, generation).await?;
        let (outbox, work, payload) = computer_original.as_ref();
        let frozen = binding(outbox, work, payload)?;
        let result = terminal_result(outbox, work.clone(), payload)?;
        Ok((work.clone(), frozen.origin, result))
    }

    pub(crate) async fn wait_computer_result(
        &self,
        action: &str,
        generation: &str,
        run_id: &str,
        actor_id: &str,
        device_id: &str,
    ) -> Result<Option<WaitOutcome>, DbErr> {
        let txn = self.db.begin().await?;
        let result = async {
            let Some(outbox) = agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(generation))
                .one(&txn)
                .await?
            else {
                return Ok(None);
            };
            if outbox.computer_binding_json.is_none() {
                return Ok(None);
            }
            let computer_original = original_on(&txn, generation).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if work.conversation_id != run_id
                || work.actor_id != actor_id
                || (!device_id.is_empty() && work.target_device_id != device_id)
                || work.action_request_id != action
            {
                return Err(invalid());
            }
            let binding = binding(outbox, work, payload)?;
            let identity = identity(work, payload);
            let running = super::computer_background::task_on(
                &txn,
                work,
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?,
            )
            .await?
            .is_some_and(|task| {
                matches!(
                    task.state,
                    desk_diagnose_core::dynamic_run::BackgroundTaskState::Running
                        | desk_diagnose_core::dynamic_run::BackgroundTaskState::CancelRequested
                )
            });
            Ok(Some(
                match terminal_result(outbox, work.clone(), payload)? {
                    Some(original) => original.into_wait(),
                    None if running => WaitOutcome::StillRunning,
                    None => WaitOutcome::UnknownWithIdentity {
                        action: identity,
                        original_call_id: binding.origin.tool_call_id,
                    },
                },
            ))
        }
        .await;
        txn.rollback().await?;
        result
    }

    pub(crate) async fn accept_computer_completion(
        &self,
        connection: &str,
        audience: &str,
        frame: &str,
        completed: &ComputerActionCompleted,
    ) -> Result<CompletionObservation, DbErr> {
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(SQLITE_COMPLETION_BUSY_BUDGET_MS);
        let mut delay = SQLITE_COMPLETION_BUSY_INITIAL_DELAY_MS;
        loop {
            let txn =
                crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
            let result = self
                .accept_computer_completion_on(&txn, connection, audience, frame, completed)
                .await;
            let result = match result {
                Ok(result) => {
                    if let Some(ops) = &result.operations
                        && let Some(conv) = agent_action_item::Entity::find_by_id(ops.work_id)
                            .select_only()
                            .column(agent_action_item::Column::ConversationId)
                            .into_tuple::<String>()
                            .one(&txn)
                            .await?
                    {
                        desk_agent_data_store::agent_view_clock::bump_on(&txn, &conv).await?;
                    }
                    txn.commit().await.map(|_| result)
                }
                Err(error) => {
                    txn.rollback().await.ok();
                    Err(error)
                }
            };
            match result {
                Err(error)
                    if retryable_sqlite_write_contention(&error)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(
                        std::time::Duration::from_millis(delay)
                            .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                    )
                    .await;
                    delay = delay
                        .saturating_mul(2)
                        .min(SQLITE_COMPLETION_BUSY_MAX_DELAY_MS);
                }
                Ok(report) => {
                    // Only committed, authenticated facts enter the side channel.
                    report.submit(completed);
                    crate::remote_tool_edge::global_computer_action_pending()
                        .notify_waiters(&completed.execution_generation);
                    return Ok(report.observation);
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn accept_computer_completion_on(
        &self,
        txn: &DatabaseTransaction,
        connection: &str,
        audience: &str,
        frame: &str,
        completed: &ComputerActionCompleted,
    ) -> Result<CompletionReport, DbErr> {
        if frame != completed.execution_generation {
            return Err(invalid());
        }
        let computer_original = original_on(txn, frame).await?;
        let (outbox, work, payload) = computer_original.as_ref();
        if completed.work_id != work.id.to_string()
            || completed.action_request_id != payload.call_id
            || audience != work.target_device_id
        {
            return Err(invalid());
        }
        if outbox.computer_binding_json.is_none() {
            // Pre-binding work and the two inline browser reads cannot acquire
            // new provenance retrospectively. Their existing waiter still checks
            // its own connection and handles the original inline completion.
            return Ok(CompletionObservation::InlineOrLegacy.into());
        }
        let binding = binding(outbox, work, payload)?;
        if binding.connection_id != connection || binding.plan.device_id != audience {
            return Err(invalid());
        }
        if work.result_json.is_some() && work.result_schema_version != Some(2) {
            return Ok(CompletionObservation::Stale.into());
        }
        let mut record = if work.result_json.is_some() {
            decode(outbox, work, payload, &binding)?
        } else {
            Record {
                schema_version: 2,
                unknown: None,
                terminal: None,
            }
        };
        if let Some(terminal) = &record.terminal {
            return Ok((if terminal.observation.native == *completed {
                CompletionObservation::Duplicate
            } else {
                CompletionObservation::Stale
            })
            .into());
        }
        let now = desk_agent_data_store::datetime::utc_now();
        let now_ms = u64::try_from(now.timestamp_millis()).map_err(|_| invalid())?;
        let reported = project_at(
            &binding.plan,
            &payload.tool_name,
            &work.conversation_id,
            &payload.canonical_input_json,
            completed,
            now_ms,
        )
        .map_err(|_| invalid())?;
        let projection = reported.projection;
        if projection.is_none()
            && let Some(unknown) = &record.unknown
        {
            return Ok((if unknown.native == *completed {
                CompletionObservation::Duplicate
            } else {
                CompletionObservation::Stale
            })
            .into());
        }
        if !matches!(
            outbox.state.as_str(),
            DISPATCH_OUTBOX_SENDING | DISPATCH_OUTBOX_OUTCOME_UNKNOWN
        ) || !matches!(
            work.status.as_str(),
            CAPABILITY_WORK_DISPATCHING | CAPABILITY_WORK_OUTCOME_UNKNOWN
        ) {
            return Ok(CompletionObservation::Stale.into());
        }
        let observation = Observation {
            native: completed.clone(),
            observed_at_unix_ms: now_ms,
        };
        let (work_status, outbox_status, result) = if let Some(projection) = projection {
            let directory_registration = if payload.tool_name
                == desk_agent_protocol::tool_names::DIRECTORY_CREATE
                && work.status == CAPABILITY_WORK_DISPATCHING
                && outbox.state == DISPATCH_OUTBOX_SENDING
                && record.unknown.is_none()
            {
                let grant = agent_capability_grant::Entity::find()
                    .filter(agent_capability_grant::Column::GrantId.eq(payload.require_grant()?))
                    .one(txn)
                    .await?;
                grant
                    .as_ref()
                    .map(decode_grant)
                    .transpose()?
                    .is_some_and(|g| {
                        desk_diagnose_core::work_directory::eligible(
                            completed,
                            &g,
                            &binding.plan.expires_at,
                            now_ms,
                        )
                    })
            } else {
                false
            };
            let receipt = binding
                .origin
                .receipt(
                    identity(work, payload),
                    1,
                    now_ms,
                    &ToolRunOutput {
                        directory_registration,
                        ui_retirements: vec![],
                        authorization: None,
                        format: desk_diagnose_core::seam::ToolOutputFormat::Json,
                        content: projection.content.clone(),
                        image_data_url: None,
                        document_preview: None,
                    },
                )
                .map_err(|_| invalid())?;
            let status = match projection.outcome {
                CapabilityDispatchOutcome::Succeeded => CAPABILITY_WORK_SUCCEEDED,
                CapabilityDispatchOutcome::Failed => CAPABILITY_WORK_FAILED,
            };
            record.terminal = Some(Terminal {
                observation,
                projection,
                receipt,
            });
            (
                status,
                DISPATCH_OUTBOX_COMPLETED,
                CompletionObservation::Stored,
            )
        } else {
            record.unknown = Some(observation);
            (
                CAPABILITY_WORK_OUTCOME_UNKNOWN,
                DISPATCH_OUTBOX_OUTCOME_UNKNOWN,
                CompletionObservation::Unknown,
            )
        };
        let json = serde_json::to_string(&record).map_err(|_| invalid())?;
        if json.len() > 512 * 1024 {
            return Err(invalid());
        }
        let changed = agent_action_item::Entity::update_many()
            .filter(agent_action_item::Column::Id.eq(work.id))
            .filter(agent_action_item::Column::Status.eq(&work.status))
            .col_expr(agent_action_item::Column::ResultJson, Expr::value(json))
            .col_expr(
                agent_action_item::Column::ResultSchemaVersion,
                Expr::value(2),
            )
            .col_expr(agent_action_item::Column::Status, Expr::value(work_status))
            .col_expr(
                agent_action_item::Column::Resolution,
                Expr::value(work_status),
            )
            .col_expr(agent_action_item::Column::UpdatedAt, Expr::value(now))
            .exec(txn)
            .await?;
        let updated = agent_capability_dispatch_outbox::Entity::update_many()
            .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
            .filter(agent_capability_dispatch_outbox::Column::State.eq(&outbox.state))
            .col_expr(
                agent_capability_dispatch_outbox::Column::State,
                Expr::value(outbox_status),
            )
            .col_expr(
                agent_capability_dispatch_outbox::Column::UpdatedAt,
                Expr::value(now),
            )
            .exec(txn)
            .await?;
        if changed.rows_affected != 1 || updated.rows_affected != 1 {
            return Err(invalid());
        }
        desk_diagnose_core::future::boxed(|| {
            history::capture_on(txn, frame, outbox, work, &binding, &record)
        })
        .await?;
        #[cfg(test)]
        pause_crash_fixture_before_commit("computer_completion_before_commit");
        Ok(CompletionReport {
            observation: result,
            operations: Some(OperationReport {
                work_id: work.id,
                steps: binding.plan.actions.len(),
                dispatched_at_ms: binding.dispatched_at_ms,
                received_at_ms: now.timestamp_millis(),
                batch: reported.batch,
            }),
        })
    }

    pub(crate) async fn read_computer_result(
        &self,
        generation: &str,
        run_id: &str,
        actor_id: &str,
        device_id: &str,
    ) -> Result<Option<OriginalResult>, DbErr> {
        let txn = self.db.begin().await?;
        let result = async {
            let computer_original = original_on(&txn, generation).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if work.conversation_id != run_id
                || work.actor_id != actor_id
                || (!device_id.is_empty() && work.target_device_id != device_id)
            {
                return Err(invalid());
            }
            terminal_result(outbox, work.clone(), payload)
        }
        .await;
        txn.rollback().await?;
        result
    }

    pub(crate) async fn consume_computer_result(
        &self,
        event: &str,
        run_id: &str,
        actor_id: &str,
        device_id: &str,
    ) -> Result<bool, DbErr> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = async {
            let Some(row) = agent_action_item::Entity::find()
                .filter(agent_action_item::Column::CompletionEventId.eq(event))
                .one(&txn)
                .await?
            else {
                return Ok(false);
            };
            if row.kind != CAPABILITY_WORK_KIND || row.result_schema_version != Some(2) {
                return Ok(false);
            }
            let outbox = agent_capability_dispatch_outbox::Entity::find()
                .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(row.id))
                .one(&txn)
                .await?
                .ok_or_else(invalid)?;
            let computer_original = original_on(&txn, &outbox.dispatch_id).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if work.conversation_id != run_id
                || work.actor_id != actor_id
                || (!device_id.is_empty() && work.target_device_id != device_id)
            {
                return Err(invalid());
            }
            if terminal_result(outbox, work.clone(), payload)?.is_none() {
                return Err(invalid());
            }
            agent_action_item::Entity::update_many()
                .filter(agent_action_item::Column::Id.eq(row.id))
                .filter(
                    agent_action_item::Column::CompletionDeliveryState
                        .is_in(["pending", "published"]),
                )
                .col_expr(
                    agent_action_item::Column::CompletionDeliveryState,
                    Expr::value("consumed"),
                )
                .exec(&txn)
                .await?;
            Ok(true)
        }
        .await;
        match result {
            Ok(value) => {
                txn.commit().await?;
                Ok(value)
            }
            Err(error) => {
                txn.rollback().await.ok();
                Err(error)
            }
        }
    }
}
