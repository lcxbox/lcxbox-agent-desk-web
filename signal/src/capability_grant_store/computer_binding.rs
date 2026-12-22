//! Identity and provenance frozen on the original, already-claimed transport.
//! Neither a binding nor acceptance is a new dispatch, grant, or task record.

use super::*;
use desk_agent_protocol::capability_provider::{CapabilityEffect, ExecutionPolicy};
use desk_agent_protocol::computer_use::{ComputerActionStarted, SealedComputerActionPlan};
use desk_diagnose_core::{action_result::ActionResultOrigin, chat::ToolCall};

pub(crate) struct FrozenAction<'a> {
    call: &'a ToolCall,
    origin: ActionResultOrigin,
    proposal: desk_diagnose_core::resolved_call::ActionProposal,
}

impl<'a> FrozenAction<'a> {
    pub(crate) fn capture(
        registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
        session: &PersistedAgentSession,
        device: &str,
        call: &'a desk_diagnose_core::resolved_call::ResolvedCall,
    ) -> Result<Self, desk_agent_protocol::AgentError> {
        let origin = ActionResultOrigin::capture_bound(registry, session, device, call)?;
        let proposal = match call.proposal() {
            Some(p) => p.clone(),
            #[cfg(test)]
            None => call.verified_proposal(session, device)?,
            #[cfg(not(test))]
            None => {
                return Err(desk_diagnose_core::subagent::invalid(
                    "Missing action proposal",
                ));
            }
        };
        Ok(Self {
            call,
            origin,
            proposal,
        })
    }
    pub(crate) fn call(&self) -> &ToolCall {
        self.call
    }
    pub(crate) fn proposal(&self) -> &desk_diagnose_core::resolved_call::ActionProposal {
        &self.proposal
    }
    pub(crate) fn origin(&self) -> &ActionResultOrigin {
        &self.origin
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComputerExecutionContract {
    pub effect: CapabilityEffect,
    pub policy: ExecutionPolicy,
    pub foreground_budget_ms: u32,
    pub chain_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComputerBinding {
    pub schema_version: u16,
    pub connection_id: String,
    pub plan: SealedComputerActionPlan,
    pub origin: ActionResultOrigin,
    /// Absent on older bindings; never inferred retrospectively for promotion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ComputerExecutionContract>,
    /// Original user-selected model sink; execution grants never imply export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_export: Option<super::computer_export::ComputerExportContext>,
    pub dispatched_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComputerAcceptance {
    pub schema_version: u16,
    pub accepted_at_unix_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptanceOutcome {
    Stored,
    Duplicate,
    Legacy,
    InlineObservation,
    Stale,
}

fn invalid() -> DbErr {
    DbErr::Custom("invalid original Computer Action binding".into())
}

/// A personal session can have no fixed device. Never reselect a target on delivery.
pub(super) fn admits_work(
    session: &PersistedAgentSession,
    work: &agent_action_item::Model,
) -> Result<bool, DbErr> {
    if !session.device_id.is_empty() {
        return Ok(session.device_id == work.target_device_id);
    }
    Ok(decode_prepared_payload(work)?
        .proposal
        .is_some_and(|p| p.admits_target(session, &work.target_device_id)))
}

pub(crate) async fn original_on<C: sea_orm::ConnectionTrait + crate::config::ConfigConnection>(
    txn: &C,
    generation: &str,
) -> Result<
    Box<(
        agent_capability_dispatch_outbox::Model,
        agent_action_item::Model,
        CapabilityDispatchPayload,
    )>,
    DbErr,
> {
    let outbox = agent_capability_dispatch_outbox::Entity::find()
        .filter(agent_capability_dispatch_outbox::Column::DispatchId.eq(generation))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let payload: CapabilityDispatchPayload =
        serde_json::from_str(&outbox.payload_json).map_err(|_| invalid())?;
    let work = agent_action_item::Entity::find_by_id(outbox.work_id)
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    let prepared = decode_prepared_payload(&work)?;
    if outbox.payload_schema_version != 2
        || work.kind != CAPABILITY_WORK_KIND
        || outbox.dispatch_id != payload.dispatch_id
        || payload.dispatch_id != generation
        || outbox.work_id != payload.work_id
        || payload.work_id != work.id
        || outbox.call_id != payload.call_id
        || payload.call_id != work.action_request_id
        || work.tool_call_id != payload.call_id
        || outbox.reservation_id != payload.reservation_id
        || u64::try_from(outbox.generation).ok() != Some(payload.generation)
        || payload.generation == 0
        || work.draft_hash != payload.canonical_input_digest_sha256
        || work.dispatched_attempt != Some(1)
        || work.dispatch_intent_at.is_none()
        || work.execution_id.as_deref()
            != Some(format!("capability:{}:{}", payload.call_id, payload.generation).as_str())
        || prepared.proposal.as_ref().is_some_and(|p| {
            desk_diagnose_core::native_ids::background_action(
                &work.conversation_id,
                &work.turn_id,
                p.call_id(),
            ) != payload.call_id
        })
        || prepared.source != payload.source
        || prepared.window_digest != payload.window_digest
        || prepared.reservation_id != payload.reservation_id
        || prepared.call_id != payload.call_id
        || prepared.generation != payload.generation
        || prepared.input_revision != payload.input_revision
        || prepared.input_watermark != payload.input_watermark
        || prepared.canonical_input_json != payload.canonical_input_json
        || prepared.canonical_input_digest_sha256 != payload.canonical_input_digest_sha256
        || prepared.provider_id != payload.provider_id
        || prepared.capability_id != payload.capability_id
        || prepared.tool_name != payload.tool_name
    {
        return Err(invalid());
    }
    let reservation = agent_grant_reservation::Entity::find()
        .filter(agent_grant_reservation::Column::ReservationId.eq(&outbox.reservation_id))
        .one(txn)
        .await?
        .ok_or_else(invalid)?;
    if reservation.work_id != work.id
        || reservation.call_id != payload.call_id
        || reservation.run_id != work.conversation_id
        || reservation.grant_id.as_deref() != payload.source.grant_id()
        || reservation.canonical_input_digest_sha256 != payload.canonical_input_digest_sha256
        || reservation.state != RESERVATION_STATUS_COMMITTED
        || u64::try_from(reservation.generation).ok() != Some(payload.generation)
    {
        return Err(invalid());
    }
    Ok(Box::new((outbox, work, payload)))
}

fn validate_execution_contract(
    execution: &ComputerExecutionContract,
    is_side_effecting: bool,
    timeout_ms: u32,
) -> Result<(), DbErr> {
    execution
        .policy
        .validate(timeout_ms)
        .map_err(|_| invalid())?;
    if execution.effect.is_side_effecting() != is_side_effecting
        || execution.foreground_budget_ms == 0
        || execution.foreground_budget_ms > 15_000
        || execution.chain_id.len() > 256
        || execution.chain_id.chars().any(char::is_control)
        || matches!(execution.policy, ExecutionPolicy::InlineOnly)
        || matches!(execution.policy, ExecutionPolicy::Adaptive { foreground_budget_ms }
            if foreground_budget_ms != execution.foreground_budget_ms)
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn validate_binding(
    binding: &ComputerBinding,
    outbox: &agent_capability_dispatch_outbox::Model,
    work: &agent_action_item::Model,
    payload: &CapabilityDispatchPayload,
) -> Result<(), DbErr> {
    binding.plan.validate().map_err(|_| invalid())?;
    binding.origin.validate().map_err(|_| invalid())?;
    let plan = &binding.plan;
    let origin = &binding.origin;
    if let Some(export) = &binding.model_export {
        export.validate()?;
    }
    if let Some(execution) = &binding.execution {
        validate_execution_contract(execution, work.is_side_effecting, plan.timeout_ms)?;
    }
    if binding.schema_version != 1
        || binding.connection_id.trim().is_empty()
        || plan.work_id != work.id.to_string()
        || plan.action_request_id != payload.call_id
        || plan.execution_generation != outbox.dispatch_id
        || plan.device_id != work.target_device_id
        || plan.approved_actor_id != work.actor_id
        || plan.approval_id != payload.require_grant()?
        || plan.draft_hash != payload.canonical_input_digest_sha256
        || origin.turn_fence.conversation_id != work.conversation_id
        || origin.turn_fence.turn_id != work.turn_id
        || origin.turn_fence.actor_id != work.actor_id
        || origin.turn_fence.device_id != work.target_device_id
        || origin.turn_fence.input_revision != payload.input_revision
        || origin.provider_id != payload.provider_id
        || origin.tool_name != payload.tool_name
        || desk_diagnose_core::native_ids::background_action(
            &work.conversation_id,
            &work.turn_id,
            &origin.tool_call_id,
        ) != payload.call_id
    {
        return Err(invalid());
    }
    if payload.tool_name == desk_diagnose_core::application_launch::TOOL_NAME {
        let [step] = plan.actions.as_slice() else {
            return Err(invalid());
        };
        let desk_agent_protocol::computer_use::ComputerActionKind::LaunchApplication(launch) =
            &step.action
        else {
            return Err(invalid());
        };
        let canonical = desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
            &payload.tool_name,
            serde_json::to_value(launch.request()).map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        if canonical != payload.canonical_input_json
            || launch.subject().device_id != work.target_device_id
            || launch.subject().input_revision != payload.input_revision
        {
            return Err(invalid());
        }
    }
    if payload.tool_name == desk_diagnose_core::tool_names::MATERIALIZE_SKILL_BUNDLE {
        let [step] = plan.actions.as_slice() else {
            return Err(invalid());
        };
        let desk_agent_protocol::computer_use::ComputerActionKind::File(
            desk_agent_protocol::computer_use::FilePatchAction::MaterializeSkillBundle {
                include_assets,
                paths,
                ..
            },
        ) = &step.action
        else {
            return Err(invalid());
        };
        let call = desk_diagnose_core::chat::ToolCall {
            id: origin.tool_call_id.clone(),
            name: payload.tool_name.clone(),
            arguments_json: payload.canonical_input_json.clone(),
        };
        let mut args =
            desk_diagnose_core::skill_materialize::SkillMaterializeArgs::parse_from_call(&call)
                .map_err(|_| invalid())?;
        args.paths.sort();
        if *include_assets != args.include_assets || *paths != args.paths {
            return Err(invalid());
        }
    }
    if desk_diagnose_core::application_batch::supports(&payload.tool_name) {
        let call = desk_diagnose_core::chat::ToolCall {
            id: origin.tool_call_id.clone(),
            name: payload.tool_name.clone(),
            arguments_json: payload.canonical_input_json.clone(),
        };
        if desk_diagnose_core::application_batch::actions(&call).map_err(|_| invalid())?
            != plan.actions
        {
            return Err(invalid());
        }
    }
    Ok(())
}

impl SignalCapabilityGrantStore {
    #[cfg(test)]
    pub(crate) async fn bind_fixture_transport(
        &self,
        connection_id: &str,
        plan: &SealedComputerActionPlan,
        session: &PersistedAgentSession,
        call: &ToolCall,
        policy: Option<&desk_diagnose_core::model_egress::ModelEgressPolicy>,
    ) -> Result<(), DbErr> {
        let resolved = desk_diagnose_core::resolved_call::ResolvedCall::fixture(call);
        let frozen = FrozenAction::capture(
            desk_diagnose_core::ai_agent::ai_agent_provider_registry_ref(),
            session,
            &plan.device_id,
            &resolved,
        )
        .map_err(|_| invalid())?;
        self.bind_computer_transport(connection_id, plan, session, &frozen, policy)
            .await
    }

    /// Called before the first socket write, using the actual original tool
    /// call. The server-minted capability call ID is not the model's call ID.
    pub(crate) async fn bind_computer_transport(
        &self,
        connection_id: &str,
        plan: &SealedComputerActionPlan,
        session: &PersistedAgentSession,
        frozen: &FrozenAction<'_>,
        model_policy: Option<&desk_diagnose_core::model_egress::ModelEgressPolicy>,
    ) -> Result<(), DbErr> {
        let call = frozen.call();
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = async {
            let computer_original = original_on(&txn, &plan.execution_generation).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if desk_diagnose_core::native_ids::background_action(
                &work.conversation_id,
                &work.turn_id,
                &call.id,
            ) != payload.call_id
                || desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
                    &call.name,
                    serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?,
                )
                .map_err(|_| invalid())?
                    != payload.canonical_input_json
            {
                return Err(invalid());
            }
            let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
            let capability = registry
                .capability_for_tool(&call.name)
                .ok_or_else(invalid)?;
            if capability.wire.capability_id != payload.capability_id
                || matches!(
                    capability.wire.execution_policy,
                    ExecutionPolicy::InlineOnly
                )
                || if desk_diagnose_core::application_batch::supports(&call.name) {
                    desk_diagnose_core::application_batch::actions(call).map_err(|_| invalid())?
                        != plan.actions
                } else {
                    plan.actions.len() != 1
                }
                || plan
                    .actions
                    .iter()
                    .any(|step| step.action.required_capability() != capability.required_capability)
            {
                return Err(invalid());
            }
            if decode_prepared_payload(work)?.proposal.as_ref() != Some(frozen.proposal()) {
                return Err(invalid());
            }
            let origin = frozen.origin().clone();
            let dispatched_at_ms = match outbox.computer_binding_json.as_deref() {
                Some(existing) => {
                    serde_json::from_str::<ComputerBinding>(existing)
                        .map_err(|_| invalid())?
                        .dispatched_at_ms
                }
                None => desk_agent_data_store::datetime::utc_now().timestamp_millis(),
            };
            let binding = ComputerBinding {
                schema_version: 1,
                connection_id: connection_id.into(),
                plan: plan.clone(),
                origin,
                model_export: model_policy
                    .map(|policy| {
                        super::computer_export::ComputerExportContext::capture(
                            policy,
                            session,
                            outbox.created_at.timestamp_millis(),
                        )
                    })
                    .transpose()?,
                execution: Some(ComputerExecutionContract {
                    effect: capability.wire.effect,
                    policy: capability.wire.execution_policy,
                    foreground_budget_ms: match capability.wire.execution_policy {
                        ExecutionPolicy::Adaptive {
                            foreground_budget_ms,
                        } => foreground_budget_ms,
                        _ => 8_000,
                    },
                    chain_id: session.chain_id.clone(),
                }),
                dispatched_at_ms,
            };
            validate_binding(&binding, outbox, work, payload)?;
            let json = serde_json::to_string(&binding).map_err(|_| invalid())?;
            if let Some(existing) = &outbox.computer_binding_json {
                if existing != &json {
                    return Err(invalid());
                }
                // This is metadata replay only; callers retain their original
                // one-shot claim and cannot use this return value to resend.
                return Ok(None);
            }
            if outbox.state != DISPATCH_OUTBOX_SENDING
                || work.status != CAPABILITY_WORK_DISPATCHING
                || work.result_json.is_some()
                || work.manual_resolved_at.is_some()
                || outbox.computer_acceptance_json.is_some()
                || desk_utils::datetime::parse_rfc3339(&plan.expires_at)
                    .map(desk_agent_data_store::datetime::to_database)
                    .map_err(|_| invalid())?
                    <= desk_agent_data_store::datetime::utc_now()
            {
                return Err(invalid());
            }
            let changed = agent_capability_dispatch_outbox::Entity::update_many()
                .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                .filter(agent_capability_dispatch_outbox::Column::State.eq(DISPATCH_OUTBOX_SENDING))
                .filter(agent_capability_dispatch_outbox::Column::ComputerBindingJson.is_null())
                .col_expr(
                    agent_capability_dispatch_outbox::Column::ComputerBindingJson,
                    Expr::value(json),
                )
                .exec(&txn)
                .await?;
            if changed.rows_affected != 1 {
                return Err(invalid());
            }
            #[cfg(test)]
            pause_crash_fixture_before_commit("computer_binding_before_commit");
            Ok(Some((work.id, dispatched_at_ms)))
        }
        .await;
        match result {
            Ok(observation) => {
                txn.commit().await?;
                if let Some((work_id, started_at)) = observation
                    && let Some(alias) =
                        desk_diagnose_core::model_observability::ObservationAlias::provider_work(
                            &work_id.to_string(),
                        )
                {
                    desk_diagnose_core::model_observability::operations::provider_dispatch(
                        alias,
                        plan.actions.len(),
                        started_at,
                        crate::model_metrics::runtime::submit,
                    );
                }
                Ok(())
            }
            Err(error) => {
                txn.rollback().await.ok();
                Err(error)
            }
        }
    }

    pub(crate) async fn accept_computer_started(
        &self,
        connection_id: &str,
        audience: &str,
        frame_request_id: &str,
        started: &ComputerActionStarted,
    ) -> Result<AcceptanceOutcome, DbErr> {
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(SQLITE_COMPLETION_BUSY_BUDGET_MS);
        let mut delay_ms = SQLITE_COMPLETION_BUSY_INITIAL_DELAY_MS;
        loop {
            match self
                .accept_computer_started_once(connection_id, audience, frame_request_id, started)
                .await
            {
                Ok(result) => return Ok(result),
                Err(error) if retryable_sqlite_write_contention(&error) => {
                    // Only retry this immutable receipt, never the socket write.
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(error);
                    }
                    tokio::time::sleep(
                        std::time::Duration::from_millis(delay_ms)
                            .min(deadline.saturating_duration_since(now)),
                    )
                    .await;
                    if tokio::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    delay_ms = delay_ms
                        .saturating_mul(2)
                        .min(SQLITE_COMPLETION_BUSY_MAX_DELAY_MS);
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn accept_computer_started_once(
        &self,
        connection_id: &str,
        audience: &str,
        frame_request_id: &str,
        started: &ComputerActionStarted,
    ) -> Result<AcceptanceOutcome, DbErr> {
        if !started.executor_accepted {
            return Ok(AcceptanceOutcome::Legacy);
        }
        if !started.confirms_executor_acceptance()
            || frame_request_id != started.execution_generation
        {
            return Err(invalid());
        }
        let txn = crate::db::begin_write(&self.db, crate::entity::agent_session::Entity).await?;
        let result = async {
            let computer_original = original_on(&txn, frame_request_id).await?;
            let (outbox, work, payload) = computer_original.as_ref();
            if !work.is_side_effecting && outbox.computer_binding_json.is_none() {
                // Inline browser observations deliberately have no durable
                // binding. An Adaptive observation (currently browser wait)
                // does have one and follows the same original acceptance path
                // without changing its read-only effect.
                if !matches!(
                    payload.tool_name.as_str(),
                    "browser_take_snapshot" | "browser_wait_for"
                ) || work.id.to_string() != started.work_id
                    || payload.call_id != started.action_request_id
                    || work.target_device_id != audience
                    || outbox.computer_acceptance_json.is_some()
                {
                    return Err(invalid());
                }
                return Ok(AcceptanceOutcome::InlineObservation);
            }
            let json = outbox
                .computer_binding_json
                .as_deref()
                .ok_or_else(invalid)?;
            let binding: ComputerBinding = serde_json::from_str(json).map_err(|_| invalid())?;
            validate_binding(&binding, outbox, work, payload)?;
            if binding.connection_id != connection_id
                || binding.plan.device_id != audience
                || binding.plan.work_id != started.work_id
                || binding.plan.action_request_id != started.action_request_id
                || binding.plan.execution_generation != started.execution_generation
            {
                return Err(invalid());
            }
            if let Some(existing) = &outbox.computer_acceptance_json {
                let receipt: ComputerAcceptance =
                    serde_json::from_str(existing).map_err(|_| invalid())?;
                if receipt.schema_version != 1
                    || receipt.accepted_at_unix_ms == 0
                    || i64::try_from(receipt.accepted_at_unix_ms).map_err(|_| invalid())?
                        >= desk_utils::datetime::parse_rfc3339(&binding.plan.expires_at)
                            .map(desk_utils::datetime::unix_millis)
                            .map_err(|_| invalid())?
                {
                    return Err(invalid());
                }
                return Ok(AcceptanceOutcome::Duplicate);
            }
            let now = desk_agent_data_store::datetime::utc_now();
            if outbox.state != DISPATCH_OUTBOX_SENDING
                || work.status != CAPABILITY_WORK_DISPATCHING
                || work.result_json.is_some()
                || work.manual_resolved_at.is_some()
                || desk_utils::datetime::parse_rfc3339(&binding.plan.expires_at)
                    .map(desk_agent_data_store::datetime::to_database)
                    .map_err(|_| invalid())?
                    <= now
            {
                return Ok(AcceptanceOutcome::Stale);
            }
            let receipt = ComputerAcceptance {
                schema_version: 1,
                accepted_at_unix_ms: u64::try_from(now.timestamp_millis())
                    .map_err(|_| invalid())?,
            };
            let changed = agent_capability_dispatch_outbox::Entity::update_many()
                .filter(agent_capability_dispatch_outbox::Column::Id.eq(outbox.id))
                .filter(agent_capability_dispatch_outbox::Column::ComputerAcceptanceJson.is_null())
                .col_expr(
                    agent_capability_dispatch_outbox::Column::ComputerAcceptanceJson,
                    Expr::value(serde_json::to_string(&receipt).map_err(|_| invalid())?),
                )
                .exec(&txn)
                .await?;
            if changed.rows_affected != 1 {
                return Err(invalid());
            }
            #[cfg(test)]
            pause_crash_fixture_before_commit("computer_acceptance_before_commit");
            Ok(AcceptanceOutcome::Stored)
        }
        .await;
        match result {
            Ok(result) => {
                txn.commit().await?;
                Ok(result)
            }
            Err(error) => {
                txn.rollback().await.ok();
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_contract_accepts_15s_desktop_foreground_budget_and_rejects_excess() {
        let within_limit = ComputerExecutionContract {
            effect: CapabilityEffect::MutateApplication,
            policy: ExecutionPolicy::Adaptive {
                foreground_budget_ms: 15_000,
            },
            foreground_budget_ms: 15_000,
            chain_id: "chain-1".into(),
        };
        assert!(validate_execution_contract(&within_limit, true, 30_000).is_ok());

        let over_limit = ComputerExecutionContract {
            policy: ExecutionPolicy::Adaptive {
                foreground_budget_ms: 15_001,
            },
            foreground_budget_ms: 15_001,
            ..within_limit
        };
        assert!(validate_execution_contract(&over_limit, true, 30_000).is_err());
    }
}
