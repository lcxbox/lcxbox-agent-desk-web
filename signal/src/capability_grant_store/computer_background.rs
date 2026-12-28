//! Background presentation of original accepted work, never a second dispatch.

use super::computer_binding::{ComputerAcceptance, ComputerBinding, original_on, validate_binding};
use super::computer_completion::terminal_result;
use super::*;
use crate::config::connection::DatabaseTransaction;
use desk_agent_protocol::capability_provider::CapabilityTaskRef;
use desk_agent_protocol::computer_use::ComputerActionResultClass;
use desk_diagnose_core::dynamic_run::{
    BACKGROUND_TASK_SCHEMA_VERSION, BackgroundTaskRecord, BackgroundTaskState,
};
use sea_orm::QueryOrder;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Promotion {
    schema_version: u16,
    pub promoted_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<super::computer_cancel::CancelIntent>,
}

fn invalid() -> DbErr {
    DbErr::Custom("invalid original Computer Action background task".into())
}

pub(super) fn bound(
    outbox: &agent_capability_dispatch_outbox::Model,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> Result<Box<ComputerBinding>, DbErr> {
    let binding: Box<ComputerBinding> = serde_json::from_str(
        outbox
            .computer_binding_json
            .as_deref()
            .ok_or_else(invalid)?,
    )
    .map_err(|_| invalid())?;
    validate_binding(&binding, outbox, work, payload)?;
    Ok(binding)
}

/// Both deadlines are anchored to the original dispatch intent. Restarting or
/// presenting a task can only consume the remaining time, never renew it.
pub(super) fn deadlines(
    outbox: &agent_capability_dispatch_outbox::Model,
    binding: &ComputerBinding,
) -> Result<(u64, u64), DbErr> {
    let start = u64::try_from(outbox.created_at.timestamp_millis()).map_err(|_| invalid())?;
    let hard = start
        .checked_add(u64::from(binding.plan.timeout_ms))
        .ok_or_else(invalid)?
        .min(
            u64::try_from(
                desk_utils::datetime::parse_rfc3339(&binding.plan.expires_at)
                    .map(desk_utils::datetime::unix_millis)
                    .map_err(|_| invalid())?,
            )
            .map_err(|_| invalid())?,
        );
    let budget = binding
        .execution
        .as_ref()
        .map_or(binding.plan.timeout_ms, |execution| {
            execution.foreground_budget_ms
        });
    Ok((
        start
            .checked_add(u64::from(budget))
            .ok_or_else(invalid)?
            .min(hard),
        hard,
    ))
}

fn acceptance(
    outbox: &agent_capability_dispatch_outbox::Model,
    binding: &ComputerBinding,
) -> Result<Option<ComputerAcceptance>, DbErr> {
    let Some(json) = &outbox.computer_acceptance_json else {
        return Ok(None);
    };
    let accepted: ComputerAcceptance = serde_json::from_str(json).map_err(|_| invalid())?;
    if accepted.schema_version != 1
        || accepted.accepted_at_unix_ms == 0
        || accepted.accepted_at_unix_ms >= deadlines(outbox, binding)?.1
    {
        return Err(invalid());
    }
    Ok(Some(accepted))
}

pub(crate) async fn task_on<C: sea_orm::ConnectionTrait + crate::config::ConfigConnection>(
    txn: &C,
    work: &agent_action_item::Model,
    now_ms: u64,
) -> Result<Option<BackgroundTaskRecord>, DbErr> {
    let Some(outbox) = agent_capability_dispatch_outbox::Entity::find()
        .filter(agent_capability_dispatch_outbox::Column::WorkId.eq(work.id))
        .one(txn)
        .await?
    else {
        return Ok(None);
    };
    let Some(json) = &outbox.computer_background_json else {
        return Ok(None);
    };
    let computer_original = original_on(txn, &outbox.dispatch_id).await?;
    let (outbox, original, payload) = computer_original.as_ref();
    if original != work {
        return Err(invalid());
    }
    let binding = bound(outbox, work, payload)?;
    let execution = binding.execution.as_ref().ok_or_else(invalid)?;
    let accepted = acceptance(outbox, &binding)?.ok_or_else(invalid)?;
    let promotion: Promotion = serde_json::from_str(json).map_err(|_| invalid())?;
    super::computer_cancel::validate_intent(&promotion.cancel, work, &promotion)?;
    let (foreground, hard) = deadlines(outbox, &binding)?;
    if promotion.schema_version != 1
        || promotion.promoted_at_unix_ms < foreground.max(accepted.accepted_at_unix_ms)
        || promotion.promoted_at_unix_ms >= hard
    {
        return Err(invalid());
    }
    let started_at = timestamp(accepted.accepted_at_unix_ms)?.to_rfc3339();
    let updated_at = work
        .updated_at
        .max(timestamp(promotion.promoted_at_unix_ms)?)
        .to_rfc3339();
    let mut record = BackgroundTaskRecord {
        schema_version: BACKGROUND_TASK_SCHEMA_VERSION,
        device_id: work.target_device_id.clone(),
        task: CapabilityTaskRef {
            task_id: payload.call_id.clone(),
            call_id: binding.origin.tool_call_id.clone(),
            run_id: work.conversation_id.clone(),
            provider_id: payload.provider_id.clone(),
            capability_id: payload.capability_id.clone(),
            input_revision: payload.input_revision,
            generation: payload.generation,
        },
        turn_id: work.turn_id.clone(),
        tool_name: payload.tool_name.clone(),
        canonical_input_digest_sha256: payload.canonical_input_digest_sha256.clone(),
        effect: execution.effect,
        execution_policy: execution.policy,
        supports_cancel: true,
        state: BackgroundTaskState::Running,
        progress_sequence: 0,
        started_at,
        updated_at,
        terminal_at: None,
        cancel_request_id: None,
        result_envelope_ids: vec![],
    };
    if let Some(result) = terminal_result(outbox, original.clone(), payload)? {
        record.state = match result.outcome {
            CapabilityDispatchOutcome::Succeeded => BackgroundTaskState::Succeeded,
            CapabilityDispatchOutcome::Failed
                if result.native_result == ComputerActionResultClass::PausedByUser =>
            {
                BackgroundTaskState::Cancelled
            }
            CapabilityDispatchOutcome::Failed => BackgroundTaskState::Failed,
        };
        record.result_envelope_ids = vec![result.receipt.envelope.envelope_id];
        record.progress_sequence = 3;
        record.terminal_at = Some(record.updated_at.clone());
    } else if work.status != CAPABILITY_WORK_DISPATCHING
        || work.manual_resolved_at.is_some()
        || now_ms >= hard
    {
        record.state = BackgroundTaskState::OutcomeUnknown;
        record.progress_sequence = 2;
        if now_ms >= hard {
            record.updated_at = timestamp(hard)?.to_rfc3339();
        }
        record.terminal_at = Some(record.updated_at.clone());
    } else if promotion.cancel.is_some() {
        record.state = BackgroundTaskState::CancelRequested;
        record.progress_sequence = 1;
    }
    record.cancel_request_id = promotion.cancel.map(|intent| intent.request_id);
    record.validate().map_err(|_| invalid())?;
    Ok(Some(record))
}

pub(crate) async fn list_on(
    txn: &DatabaseTransaction,
    run: &str,
    actor: &str,
    device: &str,
    now_ms: u64,
) -> Result<Vec<BackgroundTaskRecord>, DbErr> {
    let mut query = agent_action_item::Entity::find()
        .filter(agent_action_item::Column::Kind.eq(CAPABILITY_WORK_KIND))
        .filter(agent_action_item::Column::ConversationId.eq(run))
        .filter(agent_action_item::Column::ActorId.eq(actor))
        .order_by_asc(agent_action_item::Column::Id);
    if !device.is_empty() {
        query = query.filter(agent_action_item::Column::TargetDeviceId.eq(device));
    }
    let rows = query.all(txn).await?;
    let mut tasks = vec![];
    for row in rows {
        if let Some(task) = task_on(txn, &row, now_ms).await? {
            tasks.push(task);
        }
    }
    Ok(tasks)
}

impl SignalCapabilityGrantStore {
    pub(crate) async fn promote_computer_background(
        &self,
        generation: &str,
        run: &str,
        actor: &str,
        device: &str,
    ) -> Result<bool, DbErr> {
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = async {
            let computer_original = original_on(&txn, generation).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if work.conversation_id != run
                || work.actor_id != actor
                || work.target_device_id != device
            {
                return Err(invalid());
            }
            let binding = bound(outbox, work, payload)?;
            if binding.execution.is_none() {
                log::warn!(
                    "[computer-action] background promotion refused: generation={generation} \
                     reason=no_execution_contract"
                );
                return Ok(false);
            }
            let Some(accepted) = acceptance(outbox, &binding)? else {
                // A device acceptance that has not committed by the foreground
                // deadline (for example under heavy host load) lands here.
                log::warn!(
                    "[computer-action] background promotion refused: generation={generation} \
                     reason=not_accepted now_ms={} deadlines_ms={:?}",
                    jiff::Timestamp::now().as_millisecond(),
                    deadlines(outbox, &binding).ok()
                );
                return Ok(false);
            };
            let now =
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
            let (foreground, hard) = deadlines(outbox, &binding)?;
            // Diagnostic only; the refusal conditions are unchanged.
            let refused = if outbox.state != DISPATCH_OUTBOX_SENDING {
                Some("outbox_not_sending")
            } else if work.status != CAPABILITY_WORK_DISPATCHING {
                Some("work_not_dispatching")
            } else if work.result_json.is_some() {
                Some("result_recorded")
            } else if work.manual_resolved_at.is_some() {
                Some("manually_resolved")
            } else if work.cancel_requested_at.is_some() {
                Some("cancel_requested")
            } else if now < foreground.max(accepted.accepted_at_unix_ms) {
                Some("before_foreground_deadline")
            } else if now >= hard {
                Some("past_hard_deadline")
            } else {
                None
            };
            if let Some(reason) = refused {
                log::warn!(
                    "[computer-action] background promotion refused: generation={generation} \
                     reason={reason} now_ms={now} foreground_ms={foreground} \
                     accepted_ms={} hard_ms={hard}",
                    accepted.accepted_at_unix_ms
                );
                return Ok(false);
            }
            if outbox.computer_background_json.is_some() {
                task_on(&txn, work, now).await?.ok_or_else(invalid)?;
            } else {
                let promotion = Promotion {
                    schema_version: 1,
                    promoted_at_unix_ms: now,
                    cancel: None,
                };
                let changed = agent_capability_dispatch_outbox::Entity::update_many()
                    .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                    .filter(
                        agent_capability_dispatch_outbox::Column::ComputerBackgroundJson.is_null(),
                    )
                    .col_expr(
                        agent_capability_dispatch_outbox::Column::ComputerBackgroundJson,
                        Expr::value(serde_json::to_string(&promotion).map_err(|_| invalid())?),
                    )
                    .exec(&txn)
                    .await?;
                if changed.rows_affected != 1 {
                    return Err(invalid());
                }
            }
            Ok(true)
        }
        .await;
        match result {
            Ok(promoted) => {
                desk_agent_data_store::agent_view_clock::bump_on(&txn, run).await?;
                txn.commit().await?;
                Ok(promoted)
            }
            Err(error) => {
                txn.rollback().await?;
                Err(error)
            }
        }
    }

    pub(crate) async fn computer_foreground_remaining(
        &self,
        generation: &str,
    ) -> Result<std::time::Duration, DbErr> {
        let txn = self.db.begin().await?;
        let result = async {
            let computer_original = original_on(&txn, generation).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            let binding = bound(outbox, work, payload)?;
            let deadline = deadlines(outbox, &binding)?.0;
            let now =
                u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| invalid())?;
            Ok(std::time::Duration::from_millis(
                deadline.saturating_sub(now),
            ))
        }
        .await;
        txn.rollback().await?;
        result
    }
}
