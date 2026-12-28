//! Link budget admission to the existing immutable provider usage ledger.
use super::*;
use crate::entity::agent_delegation_reservation as reservation_row;
use desk_diagnose_core::subagent::reservation::{
    CallLedger, DelegationCallKind, DelegationCallReservation,
};

pub(super) async fn provider_usage_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    row: &reservation_row::Model,
) -> Result<Option<desk_diagnose_core::goal::GoalUsage>, DbErr> {
    let (Some(kind), Some(id), Some(_started)) = (
        &row.provider_receipt_kind,
        &row.provider_receipt_id,
        row.provider_started_at_ms,
    ) else {
        return if row.provider_receipt_kind.is_none()
            && row.provider_receipt_id.is_none()
            && row.provider_started_at_ms.is_none()
        {
            Ok(None)
        } else {
            Err(invalid())
        };
    };
    if kind != "oss_model_egress" || row.operation_kind == "tool" {
        return Err(invalid());
    }
    let Some(call) = crate::entity::model_egress_receipt::Entity::find_by_id(id)
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    let (Some(encoded), Some(completed)) = (call.usage_json, call.usage_recorded_at) else {
        return Ok(None);
    };
    let elapsed = u64::try_from(
        completed
            .timestamp_millis()
            .checked_sub(call.authorized_at.timestamp_millis())
            .ok_or_else(|| invalid())?,
    )
    .map_err(|_| invalid())?;
    let tokens = serde_json::from_str(&encoded).map_err(|_| invalid())?;
    Ok(desk_diagnose_core::subagent::reservation::known_model_usage(tokens, elapsed))
}

/// The caller holds owner/root/child controls. A reserved allocation never
/// substitutes for the planner lease or current source admission.
#[inline(never)]
fn validate_dispatch_on<'a>(
    txn: &'a crate::config::connection::DatabaseTransaction,
    reservation: &'a DelegationCallReservation,
    now_ms: i64,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<(), DbErr>> + 'a>> {
    Box::pin(validate_dispatch_on_inner(txn, reservation, now_ms))
}

async fn validate_dispatch_on_inner(
    txn: &crate::config::connection::DatabaseTransaction,
    reservation: &DelegationCallReservation,
    now_ms: i64,
) -> Result<(), DbErr> {
    let row = desk_diagnose_core::future::boxed(|| async {
        session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(&reservation.conversation_id))
            .one(txn)
            .await
    })
    .await?
    .ok_or_else(|| invalid())?;
    let session = PersistedAgentSession::decode_json(&row.state_json).map_err(|_| invalid())?;
    if session.surface != AgentSessionSurface::AiAgent
        || session.version != row.version
        || session.input_revision != reservation.input_revision
        || session.control_revision != reservation.control_revision
    {
        return Err(invalid());
    }
    desk_diagnose_core::future::boxed(|| async {
        parent_on(
            txn,
            &reservation.root_conversation_id,
            &session.actor_id,
            &session.device_id,
        )
        .await
    })
    .await?;
    if let Some(review) = &reservation.review_authority {
        desk_diagnose_core::future::boxed(|| async {
            super::review_budget::validate_review_scope_on(txn, review, now_ms).await
        })
        .await?;
    } else {
        let token = reservation.planning_lease_token.ok_or_else(|| invalid())?;
        if !session.turn_state.is_active()
            || session.lease_token != token
            || row.lease_token != token as i64
            || row
                .lease_deadline
                .is_none_or(|deadline| deadline.timestamp_millis() <= now_ms)
        {
            return Err(invalid());
        }
    }
    if !ledger_current_on(txn, reservation, &session).await? {
        return Err(invalid());
    }
    Ok(())
}

/// Whether the reservation's ledger still admits calls of this session: the
/// main conversation's open source, or the subagent's current activation.
async fn ledger_current_on(
    txn: &crate::config::connection::DatabaseTransaction,
    reservation: &DelegationCallReservation,
    session: &PersistedAgentSession,
) -> Result<bool, DbErr> {
    match &reservation.ledger {
        CallLedger::Source {
            group_id,
            source_epoch,
            ..
        } => {
            let source = desk_diagnose_core::future::boxed(|| async {
                group_row::Entity::find()
                    .filter(group_row::Column::GroupId.eq(group_id))
                    .filter(
                        group_row::Column::RootConversationId.eq(&reservation.root_conversation_id),
                    )
                    .one(txn)
                    .await
            })
            .await?
            .ok_or_else(|| invalid())?;
            let group = decode_group(&source)?;
            if group.source_epoch != *source_epoch
                || session.delegation_group_id.as_ref() != Some(group_id)
                || !session.agent_role.is_main()
                || session.main_stopped
                || !group.can_interpret(session.input_revision, session.control_revision)
            {
                return Ok(false);
            }
            desk_diagnose_core::future::boxed(|| async {
                super::scheduled_source::current_scheduled_source_on(txn, &source).await
            })
            .await?;
            Ok(true)
        }
        CallLedger::SubAgent {
            subagent_id,
            activation,
        } => {
            let row =
                desk_agent_data_store::subagent_store::by_child_on(txn, &session.conversation_id)
                    .await
                    .map_err(store_error)?;
            Ok(row.is_some_and(|row| {
                row.subagent_id == *subagent_id
                    && u64::try_from(row.activation).ok() == Some(*activation)
                    && row.deleted_at_ms.is_none()
            }) && check_child_action_on(txn, session).await?)
        }
    }
}

impl SubAgentStore {
    /// A second boundary cannot reuse this reservation, including exact replay.
    /// No provider I/O occurs until this short transaction has committed.
    #[cfg(test)]
    pub async fn link_model_receipt(
        &self,
        reservation: &DelegationCallReservation,
        provider_receipt_id: &str,
        now_ms: i64,
    ) -> Result<(), DbErr> {
        reservation.validate().map_err(|_| invalid())?;
        if matches!(reservation.kind, DelegationCallKind::Tool)
            || provider_receipt_id.is_empty()
            || provider_receipt_id.len() > 256
            || now_ms <= 0
        {
            return Err(invalid());
        }
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        Self::link_model_receipt_on(&txn, reservation, provider_receipt_id, now_ms).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Join source/lease validation, linkage and the durable provider-start fence.
    /// The caller rolls back on error and sends no request before commit.
    pub(crate) async fn link_model_receipt_on(
        txn: &crate::config::connection::DatabaseTransaction,
        reservation: &DelegationCallReservation,
        provider_receipt_id: &str,
        now_ms: i64,
    ) -> Result<(), DbErr> {
        reservation.validate().map_err(|_| invalid())?;
        if matches!(reservation.kind, DelegationCallKind::Tool)
            || provider_receipt_id.is_empty()
            || provider_receipt_id.len() > 256
            || now_ms <= 0
        {
            return Err(invalid());
        }
        validate_dispatch_on(txn, reservation, now_ms).await?;
        let old = reservation_row::Entity::find()
            .filter(reservation_row::Column::ReservationId.eq(&reservation.reservation_id))
            .one(txn)
            .await?
            .ok_or_else(|| invalid())?;
        if super::decode_reservation(&old)? != *reservation
            || old.state != "reserved"
            || old.provider_receipt_id.is_some()
            || old.provider_receipt_kind.is_some()
            || old.provider_started_at_ms.is_some()
        {
            return Err(invalid());
        }
        super::scheduled_budget::validate_dispatch_on(txn, &old, reservation).await?;
        if let Some(review) = &reservation.review_authority {
            let claimed = crate::entity::agent_approval_review::Entity::find()
                .filter(
                    crate::entity::agent_approval_review::Column::CandidateId
                        .eq(&review.candidate_id),
                )
                .one(txn)
                .await?
                .ok_or_else(|| invalid())?;
            if claimed.delegation_reservation_id.as_deref()
                != Some(reservation.reservation_id.as_str())
            {
                return Err(invalid());
            }
            super::review_budget::mark_review_dispatch_on(
                txn,
                review,
                "oss_model_egress",
                provider_receipt_id,
                now_ms,
            )
            .await?;
        }
        let changed = reservation_row::Entity::update_many()
            .set(reservation_row::ActiveModel {
                provider_receipt_id: Set(Some(provider_receipt_id.into())),
                provider_receipt_kind: Set(Some("oss_model_egress".into())),
                provider_started_at_ms: Set(Some(now_ms)),
                version: Set(old.version.checked_add(1).ok_or_else(|| invalid())?),
                ..Default::default()
            })
            .filter(reservation_row::Column::Id.eq(old.id))
            .filter(reservation_row::Column::Version.eq(old.version))
            .filter(reservation_row::Column::State.eq("reserved"))
            .filter(reservation_row::Column::ProviderReceiptId.is_null())
            .exec(txn)
            .await?;
        if changed.rows_affected != 1 {
            return Err(invalid());
        }
        Ok(())
    }

    /// Recover an allocation whose planner disappeared before the atomic
    /// provider-start commit. A live queued call keeps its reservation.
    async fn reconcile_unstarted_model(
        &self,
        reservation: &DelegationCallReservation,
        now_ms: i64,
    ) -> Result<bool, DbErr> {
        if matches!(reservation.kind, DelegationCallKind::Tool) {
            return Ok(false);
        }
        let txn = crate::db::begin_write(&self.db, session_row::Entity).await?;
        let row = reservation_row::Entity::find()
            .filter(reservation_row::Column::ReservationId.eq(&reservation.reservation_id))
            .one(&txn)
            .await?
            .ok_or_else(|| invalid())?;
        if super::decode_reservation(&row)? != *reservation {
            return Err(invalid());
        }
        if row.state == "settled" || row.provider_receipt_id.is_some() {
            return Ok(false);
        }
        let live = session_row::Entity::find()
            .filter(session_row::Column::ConversationId.eq(&reservation.conversation_id))
            .one(&txn)
            .await?;
        let mut planner_live = false;
        if let Some(live) = live {
            let held =
                PersistedAgentSession::decode_json(&live.state_json).map_err(|_| invalid())?;
            planner_live = held.turn_state.is_active()
                && Some(held.lease_token) == reservation.planning_lease_token
                && u64::try_from(live.lease_token).ok() == reservation.planning_lease_token
                && held.input_revision == reservation.input_revision
                && held.control_revision == reservation.control_revision
                && live
                    .lease_deadline
                    .is_some_and(|deadline| deadline.timestamp_millis() > now_ms);
            if let Some(review) = &reservation.review_authority {
                planner_live = super::review_budget::validate_review_scope_on(&txn, review, now_ms)
                    .await
                    .is_ok();
            }
            planner_live &= ledger_current_on(&txn, reservation, &held).await?;
        }
        if planner_live {
            return Ok(false);
        }
        let goal_actual = match &reservation.ledger {
            CallLedger::Source {
                source_goal_upper, ..
            } => source_goal_upper.map(|_| Default::default()),
            CallLedger::SubAgent { .. } => None,
        };
        super::funding::settle_call_budget_on(
            &txn,
            reservation,
            desk_agent_data_store::delegation_budget::BudgetSettlement::Known(Default::default()),
            goal_actual,
            now_ms,
        )
        .await?;
        if goal_actual.is_some() {
            desk_agent_data_store::agent_view_clock::bump_on(
                &txn,
                &reservation.root_conversation_id,
            )
            .await?;
        }
        txn.commit().await?;
        Ok(true)
    }

    /// Usage reconciliation alone cannot wake a planner or re-arm provider I/O.
    pub async fn reconcile_model_usage(
        &self,
        after_id: i64,
        limit: u32,
    ) -> Result<(i64, u32), DbErr> {
        if after_id < 0 || !(1..=100).contains(&limit) {
            return Err(invalid());
        }
        let rows = reservation_row::Entity::find()
            .filter(reservation_row::Column::Id.gt(after_id))
            .filter(reservation_row::Column::State.is_in(["reserved", "usage_unknown"]))
            .filter(reservation_row::Column::OperationKind.is_in([
                "model",
                "context_summary",
                "approval_review",
                "safety_review",
            ]))
            .order_by_asc(reservation_row::Column::Id)
            .limit(u64::from(limit))
            .all(&self.db.read())
            .await?;
        let next_cursor = if rows.len() < limit as usize {
            0
        } else {
            rows.last().map_or(0, |row| row.id)
        };
        let mut settled = 0;
        for row in rows {
            let result = async {
                let receipt = super::decode_reservation(&row)?;
                if row.provider_receipt_id.is_none() {
                    return self
                        .reconcile_unstarted_model(
                            &receipt,
                            jiff::Timestamp::now().as_millisecond(),
                        )
                        .await;
                }
                if let Some(actual) = provider_usage_on(&self.db, &row).await? {
                    self.settle_runtime_call(
                        &receipt,
                        desk_diagnose_core::seam::DelegationCallSettlement::Known(actual),
                        jiff::Timestamp::now().as_millisecond(),
                    )
                    .await?;
                    Ok::<_, DbErr>(true)
                } else {
                    Ok(false)
                }
            }
            .await;
            match result {
                Ok(true) => settled += 1,
                Ok(false) => {}
                Err(error) => log::warn!(
                    "[subagent] provider usage reconciliation failed for reservation {}: {error}",
                    row.reservation_id
                ),
            }
        }
        Ok((next_cursor, settled))
    }

    pub async fn run_usage_reconciler(self) {
        let mut cursor = 0;
        loop {
            match self.reconcile_model_usage(cursor, 50).await {
                Ok((next, _)) => cursor = next,
                Err(error) => log::warn!("[subagent] provider usage scan failed: {error}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    }
}
