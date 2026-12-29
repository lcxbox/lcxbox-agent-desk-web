//! Bind each model budget reservation to the currently held fresh-task session.
use super::{ScheduleStore, ScheduleStoreError, TaskBudgetKind, TaskBudgetRequest};
use crate::config::connection::DatabaseTransaction;
use crate::entity::{agent_session, agent_task_budget_reservation};
use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession, TriggerOrigin};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, Set};

impl ScheduleStore {
    /// The caller holds current owner/device policy locks and derives the budget
    /// digest and token upper bound from the final provider request. This checks
    /// both durable execution identities, but does not grant model egress or commit.
    /// Add current model policy and the provider-start record in this transaction,
    /// recheck authority after any further lock wait, then commit before HTTP.
    pub async fn reserve_fresh_model_budget_on(
        txn: &DatabaseTransaction,
        held: &PersistedAgentSession,
        request: &TaskBudgetRequest<'_>,
    ) -> Result<agent_task_budget_reservation::Model, ScheduleStoreError> {
        if request.kind != TaskBudgetKind::ModelTokens
            || held.actor_id != request.owner.to_string()
            || held.device_id != request.device
            || held.conversation_id != request.run_id
            || held.lease_token == 0
            || held.lease_token > i64::MAX as u64
            || held.version <= 0
            || held.surface != AgentSessionSurface::AiAgent
            || held.trigger_origin != TriggerOrigin::ScheduledTask
            || held.turn_state != desk_diagnose_core::session::TurnState::Running
            || held.current_request_id.as_deref() != Some(request.run_id)
            || held.current_turn_id.as_deref().is_none_or(str::is_empty)
            || held.active_control_connection_id.is_some()
            || held.input_revision != 1
        {
            return Err(ScheduleStoreError::Conflict);
        }
        // Task -> session matches cancellation, paired renewal and tool dispatch.
        let authority = desk_agent_data_store::schedule::lock_run_authority(
            txn,
            request.owner,
            request.device,
            request.run_id,
            request.node,
            request.lease_epoch,
        )
        .await?;
        if held.current_turn_id.as_deref() != Some(authority.run().turn_id.as_str()) {
            return Err(ScheduleStoreError::Conflict);
        }
        let locked = agent_session::Entity::update_many()
            .set(agent_session::ActiveModel {
                lease_token: Set(held.lease_token as i64),
                ..Default::default()
            })
            .filter(agent_session::Column::ConversationId.eq(request.run_id))
            .filter(agent_session::Column::ActorId.eq(&held.actor_id))
            .filter(agent_session::Column::DeviceId.eq(request.device))
            .filter(agent_session::Column::Version.eq(held.version))
            .filter(agent_session::Column::LeaseToken.eq(held.lease_token as i64))
            .exec(txn)
            .await?;
        if locked.rows_affected != 1 {
            return Err(ScheduleStoreError::Conflict);
        }
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq(request.run_id))
            .one(txn)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        let current = PersistedAgentSession::decode_json(&row.state_json)
            .map_err(|_| ScheduleStoreError::Invalid)?;
        let now = desk_agent_data_store::schedule::authority_now(txn).await?;
        if current != *held
            || row
                .lease_deadline
                .is_none_or(|d| d.timestamp_millis() <= now)
        {
            return Err(ScheduleStoreError::Conflict);
        }
        // This rechecks the parent after the session lock and reserves exactly one
        // logical request. A quota record alone is never proof of provider dispatch.
        desk_agent_data_store::schedule::reserve_task_budget(txn, request).await
    }
}

/// Metadata returned only after all transaction-local checks succeed.
/// The caller still must commit successfully before contacting the provider.
pub struct FreshModelDispatch {
    pub budget: agent_task_budget_reservation::Model,
    pub receipt: crate::entity::model_egress_receipt::Model,
}

impl ScheduleStore {
    #[cfg(test)]
    pub(crate) fn model_dispatch_budget_key(ordinal: u64, compression: Option<&str>) -> String {
        Self::model_dispatch_budget_key_for_turn(ordinal, compression, "", None)
    }

    pub(crate) fn model_dispatch_budget_key_for_turn(
        ordinal: u64,
        compression: Option<&str>,
        run_id: &str,
        turn_id: Option<&str>,
    ) -> String {
        compression.map_or_else(
            || {
                if let Some(turn_id) = turn_id
                    && !turn_id.is_empty()
                    && !run_id.is_empty()
                    && turn_id != format!("{run_id}-turn")
                {
                    format!("{turn_id}:model-step-{ordinal}")
                } else {
                    format!("model-step-{ordinal}")
                }
            },
            |identity| format!("model-compression-{}", super::digest(identity)),
        )
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    #[test]
    fn compression_budget_identity_survives_restarted_ordinals_and_separates_generations() {
        let key = ScheduleStore::model_dispatch_budget_key(2, Some("first-prefix"));
        assert_eq!(
            key,
            ScheduleStore::model_dispatch_budget_key(1, Some("first-prefix"))
        );
        assert_ne!(
            key,
            ScheduleStore::model_dispatch_budget_key(2, Some("next-prefix"))
        );
        assert_ne!(key, ScheduleStore::model_dispatch_budget_key(2, None));
        assert_ne!(
            ScheduleStore::model_dispatch_budget_key(1, None),
            ScheduleStore::model_dispatch_budget_key(2, None)
        );
        assert_eq!(
            ScheduleStore::model_dispatch_budget_key_for_turn(1, None, "run-1", Some("run-1-turn")),
            "model-step-1"
        );
        assert_eq!(
            ScheduleStore::model_dispatch_budget_key_for_turn(
                1,
                None,
                "run-1",
                Some("run-1-turn-2")
            ),
            "run-1-turn-2:model-step-1"
        );
    }
}

impl ScheduleStore {
    /// Atomically bind quota, current session and a unique dispatch intent.
    /// The projection must come from the current model egress authorizer; this
    /// routine does not infer authorization from historical labels or receipts.
    /// Any error requires rollback of the caller's entire transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_fresh_model_dispatch_on(
        txn: &DatabaseTransaction,
        held: &PersistedAgentSession,
        request: &TaskBudgetRequest<'_>,
        export_authorization_id: &str,
        ordinal: u64,
        compression: Option<&str>,
        input_snapshot: &desk_diagnose_core::model_egress::NativeModelInputSnapshot,
    ) -> Result<FreshModelDispatch, ScheduleStoreError> {
        super::key(export_authorization_id)?;
        let audit = input_snapshot
            .audit()
            .map_err(|_| ScheduleStoreError::Invalid)?;
        if ordinal == 0
            || ordinal > i32::MAX as u64
            || request.logical_key
                != Self::model_dispatch_budget_key_for_turn(
                    ordinal,
                    compression,
                    request.run_id,
                    held.current_turn_id.as_deref(),
                )
            || !matches!(
                audit.destination,
                desk_agent_protocol::data_lineage::DestinationIdentity::Model { .. }
            )
        {
            return Err(ScheduleStoreError::Invalid);
        }
        let budget = Self::reserve_fresh_model_budget_on(txn, held, request).await?;
        let receipt = crate::model_egress_store::SignalModelEgressStore::record_snapshot_intent_on(
            txn,
            format!("task-model-{}", budget.reservation_id),
            export_authorization_id.to_owned(),
            ordinal,
            input_snapshot,
        )
        .await?;
        // A duplicate receipt is an error, never evidence that sending is safe.
        // Revalidate after the insert lock wait. The same logical budget is reused,
        // not charged twice, and a failure rolls back both quota and intent.
        let current = Self::reserve_fresh_model_budget_on(txn, held, request).await?;
        if current != budget {
            return Err(ScheduleStoreError::Conflict);
        }
        Ok(FreshModelDispatch { budget, receipt })
    }
}

impl ScheduleStore {
    /// Late usage is accounting only and never restores a cancelled/revoked run.
    /// A missing or incomplete provider usage receipt leaves the quota reserved.
    pub async fn settle_fresh_model_dispatch_on(
        txn: &DatabaseTransaction,
        owner: i32,
        run_id: &str,
        ordinal: u32,
        compression: Option<&str>,
    ) -> Result<agent_task_budget_reservation::Model, ScheduleStoreError> {
        let run_turn_id = crate::entity::agent_schedule_run::Entity::find()
            .filter(crate::entity::agent_schedule_run::Column::RunId.eq(run_id))
            .one(txn)
            .await?
            .map(|r| r.turn_id);
        let budget_key = Self::model_dispatch_budget_key_for_turn(
            u64::from(ordinal),
            compression,
            run_id,
            run_turn_id.as_deref(),
        );
        let budget = agent_task_budget_reservation::Entity::find()
            .filter(agent_task_budget_reservation::Column::OwnerUserId.eq(owner))
            .filter(agent_task_budget_reservation::Column::RunId.eq(run_id))
            .filter(agent_task_budget_reservation::Column::Kind.eq("model_tokens"))
            .filter(agent_task_budget_reservation::Column::LogicalKey.eq(budget_key))
            .one(txn)
            .await?
            .ok_or(ScheduleStoreError::NotFound)?;
        let receipt = crate::entity::model_egress_receipt::Entity::find_by_id(format!(
            "task-model-{}",
            budget.reservation_id
        ))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
        if owner <= 0
            || ordinal == 0
            || i32::try_from(ordinal).ok() != Some(receipt.model_call_ordinal)
        {
            return Err(ScheduleStoreError::Conflict);
        }
        let usage: desk_diagnose_core::chat::TokenUsage = serde_json::from_str(
            receipt
                .usage_json
                .as_deref()
                .ok_or(ScheduleStoreError::Conflict)?,
        )
        .map_err(|_| ScheduleStoreError::Invalid)?;
        let units = desk_diagnose_core::schedule::model_usage::terminal_token_units(&usage)
            .ok_or(ScheduleStoreError::Invalid)?;
        desk_agent_data_store::schedule::settle_task_model_budget(
            txn,
            owner,
            run_id,
            &budget.reservation_id,
            units,
            &receipt.receipt_id,
        )
        .await
    }
}
