//! Planner-budget entry points own transactions and never hold them over I/O.
use super::*;
use desk_diagnose_core::{
    goal::GoalUsage,
    subagent::{
        budget::Usage,
        reservation::{CallAdmission, DelegationCallKind, DelegationCallReservation},
    },
};

impl SubAgentStore {
    pub async fn reserve_runtime_call(
        &self,
        session: &PersistedAgentSession,
        logical_id: &str,
        kind: DelegationCallKind,
        arguments_sha256: &str,
        upper: GoalUsage,
        now_ms: i64,
    ) -> Result<CallAdmission, DbErr> {
        if session.agent_role.subagent().is_some() {
            return self
                .reserve_subagent_call(session, logical_id, kind, arguments_sha256, upper, now_ms)
                .await;
        }
        let Some(group_id) = session.delegation_group_id.as_deref() else {
            return if session.agent_role.is_main()
                && session.trigger_origin
                    != desk_diagnose_core::session::TriggerOrigin::ScheduledTask
            {
                Ok(CallAdmission::Untracked)
            } else {
                Err(invalid())
            };
        };
        if upper.slices != 0 {
            return Err(invalid());
        }
        let allocation = Usage {
            model_calls: u64::from(upper.model_calls),
            tool_calls: u64::from(upper.tool_calls),
            tokens: upper.total_tokens().ok_or_else(|| invalid())?,
        };
        let root = session.conversation_id.as_str();
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;

        let group = group_row::Entity::find()
            .filter(group_row::Column::GroupId.eq(group_id))
            .filter(group_row::Column::RootConversationId.eq(root))
            .filter(group_row::Column::ActorId.eq(&session.actor_id))
            .filter(group_row::Column::DeviceId.eq(&session.device_id))
            .one(&txn)
            .await?
            .ok_or_else(|| invalid())?;
        let group = decode_group(&group)?;
        if session.trigger_origin == desk_diagnose_core::session::TriggerOrigin::GoalContinuation {
            let segment = session
                .focus_epoch
                .goal_segment
                .as_ref()
                .ok_or_else(|| invalid())?;
            if group.source.goal_id() != Some(segment.goal_id.as_str()) {
                return Err(invalid());
            }
        }
        let goal_upper = group.source.goal_id().map(|_| upper);
        let result = reserve_call_budget_on(
            &txn,
            session,
            logical_id,
            kind,
            arguments_sha256,
            allocation,
            goal_upper,
            now_ms,
        )
        .await;
        let receipt = match result {
            Ok(BudgetAdmission::Reserved(reservation)) => CallAdmission::Reserved(reservation),
            Ok(BudgetAdmission::Rejected(reason)) => {
                txn.rollback().await?;
                return Ok(CallAdmission::Rejected(reason));
            }
            // Retries resolve the original operation ledger. Returning a prior
            // receipt here would authorize a second physical call with one charge.
            Ok(BudgetAdmission::AlreadyReserved(_) | BudgetAdmission::Settled(_, _)) => {
                return Err(DbErr::Custom(
                    "delegation logical call was already admitted".into(),
                ));
            }
            Err(error) => return Err(error),
        };
        if goal_upper.is_some() {
            desk_agent_data_store::agent_view_clock::bump_on(&txn, root).await?;
        }
        txn.commit().await?;
        Ok(receipt)
    }

    /// A subagent's call against its activation quota.
    async fn reserve_subagent_call(
        &self,
        session: &PersistedAgentSession,
        logical_id: &str,
        kind: DelegationCallKind,
        arguments_sha256: &str,
        upper: GoalUsage,
        now_ms: i64,
    ) -> Result<CallAdmission, DbErr> {
        if upper.slices != 0 {
            return Err(invalid());
        }
        let allocation = Usage {
            model_calls: u64::from(upper.model_calls),
            tool_calls: u64::from(upper.tool_calls),
            tokens: upper.total_tokens().ok_or_else(|| invalid())?,
        };
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let receipt = match reserve_call_budget_on(
            &txn,
            session,
            logical_id,
            kind,
            arguments_sha256,
            allocation,
            None,
            now_ms,
        )
        .await?
        {
            BudgetAdmission::Reserved(reservation) => CallAdmission::Reserved(reservation),
            BudgetAdmission::Rejected(reason) => {
                txn.rollback().await?;
                return Ok(CallAdmission::Rejected(reason));
            }
            BudgetAdmission::AlreadyReserved(_) | BudgetAdmission::Settled(_, _) => {
                return Err(DbErr::Custom(
                    "delegation logical call was already admitted".into(),
                ));
            }
        };
        txn.commit().await?;
        Ok(receipt)
    }

    pub async fn settle_runtime_call(
        &self,
        reservation: &DelegationCallReservation,
        settlement: desk_diagnose_core::seam::DelegationCallSettlement,
        now_ms: i64,
    ) -> Result<(), DbErr> {
        use desk_agent_data_store::delegation_budget::BudgetSettlement;
        use desk_diagnose_core::seam::DelegationCallSettlement;

        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;

        let row = crate::entity::agent_delegation_reservation::Entity::find()
            .filter(
                crate::entity::agent_delegation_reservation::Column::ReservationId
                    .eq(&reservation.reservation_id),
            )
            .one(&txn)
            .await?
            .ok_or_else(|| invalid())?;
        if super::decode_reservation(&row)? != *reservation {
            return Err(invalid());
        }
        let (budget_settlement, actual_goal) = match settlement {
            DelegationCallSettlement::SpeculativeAborted => {
                if reservation.kind == DelegationCallKind::Tool {
                    return Err(invalid());
                }
                let goal_actual = match &reservation.ledger {
                    desk_diagnose_core::subagent::reservation::CallLedger::Source {
                        source_goal_upper,
                        ..
                    } => source_goal_upper.map(|_| GoalUsage::default()),
                    desk_diagnose_core::subagent::reservation::CallLedger::SubAgent { .. } => None,
                };
                (BudgetSettlement::SpeculativeAborted, goal_actual)
            }
            DelegationCallSettlement::Known(_) | DelegationCallSettlement::Unknown => {
                let actual = match settlement {
                    DelegationCallSettlement::Known(usage) => Some(usage),
                    DelegationCallSettlement::Unknown => None,
                    DelegationCallSettlement::SpeculativeAborted => unreachable!(),
                };
                let actual = if row.provider_receipt_id.is_some() {
                    let recorded = model_receipt::provider_usage_on(&txn, &row).await?;
                    if let (Some(claimed), Some(recorded)) = (actual, recorded)
                        && (claimed.input_tokens != recorded.input_tokens
                            || claimed.output_tokens != recorded.output_tokens
                            || claimed.cache_read_tokens != recorded.cache_read_tokens
                            || claimed.cache_write_tokens != recorded.cache_write_tokens
                            || claimed.model_calls != recorded.model_calls
                            || claimed.tool_calls != recorded.tool_calls)
                    {
                        return Err(invalid());
                    }
                    // Both regular completion and crash reconciliation use the same
                    // immutable timestamp/usage fact, so settlement replays agree.
                    recorded
                } else if reservation.kind != DelegationCallKind::Tool {
                    // Linkage and provider-start now commit together. Under the same
                    // source/control lock, no link proves no physical call was admitted.
                    if actual.is_some_and(|usage| usage != GoalUsage::default()) {
                        return Err(invalid());
                    }
                    Some(GoalUsage::default())
                } else {
                    actual
                };
                let budget_settlement = actual
                    .map(|actual| -> Result<BudgetSettlement, DbErr> {
                        if actual.slices != 0 {
                            return Err(invalid());
                        }
                        Ok(BudgetSettlement::Known(Usage {
                            model_calls: u64::from(actual.model_calls),
                            tool_calls: u64::from(actual.tool_calls),
                            tokens: actual.total_tokens().ok_or_else(|| invalid())?,
                        }))
                    })
                    .transpose()?
                    .unwrap_or(BudgetSettlement::Unknown);
                let actual_goal = match &reservation.ledger {
                    desk_diagnose_core::subagent::reservation::CallLedger::Source {
                        source_goal_upper,
                        ..
                    } => source_goal_upper.and(actual),
                    desk_diagnose_core::subagent::reservation::CallLedger::SubAgent { .. } => None,
                };
                (budget_settlement, actual_goal)
            }
        };
        settle_call_budget_on(&txn, reservation, budget_settlement, actual_goal, now_ms).await?;
        if actual_goal.is_some() {
            desk_agent_data_store::agent_view_clock::bump_on(
                &txn,
                &reservation.root_conversation_id,
            )
            .await?;
        }
        txn.commit().await?;
        Ok(())
    }
}
