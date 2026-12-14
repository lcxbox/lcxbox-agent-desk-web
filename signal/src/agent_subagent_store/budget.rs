//! Durable call-cost reservations; control receipts use a separate operation kind.
use super::*;
use crate::config::connection::DatabaseTransaction;
use crate::entity::agent_delegation_reservation as reservation_row;
use desk_diagnose_core::subagent::reservation::CallRejection;
use desk_diagnose_core::subagent::{
    budget::Usage,
    reservation::{CallLedger, DelegationCallKind, DelegationCallReservation, ReviewCallAuthority},
};
use sea_orm::ActiveModelTrait;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetAdmission {
    Rejected(CallRejection),
    Reserved(DelegationCallReservation),
    /// A replay cannot admit another physical call. The host retrieves the
    /// original call ledger/result or creates a separately charged retry identity.
    AlreadyReserved(DelegationCallReservation),
    Settled(DelegationCallReservation, Usage),
}

/// The ledger's storage columns: its key and its epoch (the source epoch,
/// or the subagent's activation).
fn ledger_columns(ledger: &CallLedger) -> (&str, u64) {
    match ledger {
        CallLedger::Source {
            group_id,
            source_epoch,
            ..
        } => (group_id, *source_epoch),
        CallLedger::SubAgent {
            subagent_id,
            activation,
        } => (subagent_id, *activation),
    }
}

pub(super) fn decode_reservation(
    row: &reservation_row::Model,
) -> Result<DelegationCallReservation, DbErr> {
    let reservation: DelegationCallReservation =
        serde_json::from_str(&row.reservation_json).map_err(|_| invalid())?;
    reservation.validate().map_err(|_| invalid())?;
    let (ledger_key, epoch) = ledger_columns(&reservation.ledger);
    if row.reservation_id != reservation.reservation_id
        || row.root_conversation_id != reservation.root_conversation_id
        || row.group_id != ledger_key
        || row.conversation_id != reservation.conversation_id
        || row.task_id.is_some()
        || row.operation_kind != reservation.kind.as_str()
        || row.arguments_sha256 != reservation.arguments_sha256
        || i64::try_from(epoch).ok() != Some(row.source_epoch)
        || i64::try_from(reservation.input_revision).ok() != Some(row.input_revision)
        || i64::try_from(reservation.control_revision).ok() != Some(row.control_revision)
        || reservation
            .planning_lease_token
            .map(i64::try_from)
            .transpose()
            .map_err(|_| invalid())?
            != row.planning_lease_token
        || !matches!(row.state.as_str(), "reserved" | "usage_unknown" | "settled")
        || (row.state == "settled") != row.actual_json.is_some()
        || (row.state == "settled") != row.settled_at.is_some()
        || row.provider_receipt_id.is_some() != row.provider_receipt_kind.is_some()
        || row.provider_receipt_id.is_some() != row.provider_started_at_ms.is_some()
        || row
            .provider_receipt_id
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 256)
        || row.provider_started_at_ms.is_some_and(|at| at <= 0)
        || row
            .provider_receipt_kind
            .as_ref()
            .is_some_and(|kind| !matches!(kind.as_str(), "manager_ai_call" | "oss_model_egress"))
        || (reservation.kind == DelegationCallKind::Tool && row.provider_receipt_id.is_some())
        || row.source_schedule_budget_id.as_ref().is_some_and(|id| {
            !desk_diagnose_core::native_ids::is(
                desk_diagnose_core::native_ids::Kind::TaskBudgetReservation,
                id,
            )
        })
        || (reservation.kind == DelegationCallKind::Tool && row.source_schedule_budget_id.is_some())
        || row.version <= 0
    {
        return Err(invalid());
    }
    Ok(reservation)
}

pub(crate) async fn replace_group_on<C: ConnectionTrait + crate::config::ConfigConnection>(
    db: &C,
    old: &group_row::Model,
    group: &DelegationGroup,
    now_ms: i64,
) -> Result<(), DbErr> {
    group.validate().map_err(|_| invalid())?;
    let changed = group_row::Entity::update_many()
        .set(group_projection(group, now_ms)?)
        .filter(group_row::Column::Id.eq(old.id))
        .filter(group_row::Column::Version.eq(old.version))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(())
}

/// Join this operation to the goal/source reservation transaction. The caller
/// holds owner/root and the sorted child controls before reading these rows.
#[cfg(test)]
pub(crate) async fn reserve_budget_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    logical_call_id: &str,
    kind: DelegationCallKind,
    arguments_sha256: &str,
    upper: Usage,
    now_ms: i64,
) -> Result<BudgetAdmission, DbErr> {
    reserve_budget_with_authority_on(
        txn,
        session,
        logical_call_id,
        kind,
        arguments_sha256,
        upper,
        None,
        now_ms,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reserve_budget_with_authority_on(
    txn: &DatabaseTransaction,
    session: &PersistedAgentSession,
    logical_call_id: &str,
    kind: DelegationCallKind,
    arguments_sha256: &str,
    upper: Usage,
    review_authority: Option<&ReviewCallAuthority>,
    now_ms: i64,
) -> Result<BudgetAdmission, DbErr> {
    reserve_budget_for_session_on(
        CallSession::Current { txn, session },
        logical_call_id,
        kind,
        arguments_sha256,
        upper,
        review_authority,
        now_ms,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn reserve_budget_for_session_on(
    call: CallSession<'_>,
    logical_call_id: &str,
    kind: DelegationCallKind,
    arguments_sha256: &str,
    upper: Usage,
    review_authority: Option<&ReviewCallAuthority>,
    now_ms: i64,
) -> Result<BudgetAdmission, DbErr> {
    let txn = call.txn();
    let session = call.session();
    let subagent = session.agent_role.subagent();
    let root = subagent.map_or(session.conversation_id.as_str(), |identity| {
        identity.root_conversation_id.as_str()
    });
    // A subagent's calls count against its activation quota; the main
    // conversation's against its current source's budget.
    let (ledger, group) = match subagent {
        Some(identity) => {
            let row =
                desk_agent_data_store::subagent_store::by_child_on(txn, &session.conversation_id)
                    .await
                    .map_err(store_error)?
                    .filter(|row| {
                        row.subagent_id == identity.subagent_id
                            && row.root_conversation_id == root
                            && row.deleted_at_ms.is_none()
                    })
                    .ok_or_else(invalid)?;
            (
                CallLedger::SubAgent {
                    subagent_id: row.subagent_id,
                    activation: u64::try_from(row.activation).map_err(|_| invalid())?,
                },
                None,
            )
        }
        None => {
            let group_id = session
                .delegation_group_id
                .as_deref()
                .ok_or_else(|| invalid())?;
            let row = desk_diagnose_core::future::boxed(|| async {
                group_row::Entity::find()
                    .filter(group_row::Column::GroupId.eq(group_id))
                    .filter(group_row::Column::RootConversationId.eq(root))
                    .filter(group_row::Column::ActorId.eq(&session.actor_id))
                    .filter(group_row::Column::DeviceId.eq(&session.device_id))
                    .one(txn)
                    .await
            })
            .await?
            .ok_or_else(|| invalid())?;
            let group = current_group_on(txn, &row).await?;
            (
                CallLedger::Source {
                    group_id: group_id.into(),
                    source_epoch: group.source_epoch,
                    source_goal_upper: None,
                },
                Some((row, group)),
            )
        }
    };
    let (ledger_key, epoch) = ledger_columns(&ledger);
    let reservation_id = desk_diagnose_core::native_ids::stable(
        desk_diagnose_core::native_ids::Kind::DelegationReservation,
        &(
            root,
            ledger_key,
            &session.conversation_id,
            "delegation_budget",
            logical_call_id,
        ),
    );
    let reservation = DelegationCallReservation {
        adjustment_budget_group_id: session.adjustment_budget_group_id.clone(),
        reservation_id: reservation_id.clone(),
        logical_call_id: logical_call_id.into(),
        root_conversation_id: root.into(),
        conversation_id: session.conversation_id.clone(),
        ledger: ledger.clone(),
        kind,
        arguments_sha256: arguments_sha256.into(),
        input_revision: session.input_revision,
        control_revision: session.control_revision,
        planning_lease_token: review_authority.is_none().then_some(session.lease_token),
        review_authority: review_authority.cloned(),
        upper,
    };
    reservation.validate().map_err(|_| invalid())?;
    let mut takeover = None;
    if let Some(old) = desk_diagnose_core::future::boxed(|| async {
        reservation_row::Entity::find()
            .filter(reservation_row::Column::ReservationId.eq(&reservation_id))
            .one(txn)
            .await
    })
    .await?
    {
        let existing = decode_reservation(&old)?;
        if existing.kind != reservation.kind
            || existing.input_revision != reservation.input_revision
            || existing.control_revision != reservation.control_revision
            || existing.adjustment_budget_group_id != reservation.adjustment_budget_group_id
            || existing.ledger != reservation.ledger
            || existing.root_conversation_id != reservation.root_conversation_id
            || existing.conversation_id != reservation.conversation_id
            || existing.logical_call_id != reservation.logical_call_id
            || existing.review_authority != reservation.review_authority
        {
            return Err(invalid());
        }
        let actual: Option<Usage> = old
            .actual_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| invalid())?;
        // A reclaimed steering turn retains its logical call IDs. Only an
        // unsent call can move to the new lease. A linked provider receipt
        // remains the send fence, including for context compression.
        if matches!(
            kind,
            DelegationCallKind::Model | DelegationCallKind::ContextSummary
        ) && old.provider_receipt_id.is_none()
            && actual.is_none_or(|used| used == Usage::default())
            && existing.planning_lease_token != reservation.planning_lease_token
            && session.steering.as_deref().is_some_and(|round| {
                round.turn_id.is_some() && round.turn_id == session.current_turn_id
            })
        {
            takeover = Some((
                old.id,
                old.version,
                actual.is_none().then_some(existing.upper),
            ));
        } else {
            if existing.arguments_sha256 != reservation.arguments_sha256
                || existing.upper != reservation.upper
            {
                return Err(invalid());
            }
            return Ok(match actual {
                Some(used) => BudgetAdmission::Settled(existing, used),
                None => BudgetAdmission::AlreadyReserved(existing),
            });
        }
    }
    if session.surface != AgentSessionSurface::AiAgent
        || (review_authority.is_none() && !session.turn_state.is_active())
        || group
            .as_ref()
            .is_some_and(|(_, group)| group.source_admission != SourceAdmission::Open)
    {
        return Err(invalid());
    }
    #[cfg(test)]
    crate::stack_probe::observe(&session.conversation_id, "budget");
    let live = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(&session.conversation_id))
        .filter(session_row::Column::ActorId.eq(&session.actor_id))
        .filter(session_row::Column::DeviceId.eq(&session.device_id))
        .filter(session_row::Column::Version.eq(call.version()))
        .filter(
            session_row::Column::LeaseToken
                .eq(i64::try_from(session.lease_token).map_err(|_| invalid())?),
        )
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    if review_authority.is_none()
        && live
            .lease_deadline
            .is_none_or(|deadline| deadline.timestamp_millis() <= now_ms)
    {
        return Err(invalid());
    }
    let durable = call.read().decode(&live)?;
    if durable.agent_role != session.agent_role
        || durable.input_revision != session.input_revision
        || durable.control_revision != session.control_revision
        || (review_authority.is_none() && !durable.turn_state.is_active())
    {
        return Err(invalid());
    }
    if let Some(review) = review_authority {
        desk_diagnose_core::future::boxed(|| async {
            super::review_budget::validate_review_lease_on(txn, review, now_ms).await
        })
        .await?;
        if logical_call_id != format!("review:{}", review.attempt.call_id(&review.candidate_id))
            || arguments_sha256 != review.request_sha256
        {
            return Err(invalid());
        }
        if !durable.allows_delegated_review() || durable.main_stopped {
            return Err(invalid());
        }
    }
    match group {
        None => {
            if !root_source_live_on(txn, root, &session.actor_id).await? {
                return Ok(BudgetAdmission::Rejected(CallRejection::SourceExpired));
            }
            let CallLedger::SubAgent {
                subagent_id,
                activation,
            } = &ledger
            else {
                return Err(invalid());
            };
            if let Err(dimension) = desk_agent_data_store::subagent_store::charge_on(
                txn,
                subagent_id,
                *activation,
                upper,
            )
            .await
            .map_err(store_error)?
            {
                return Ok(BudgetAdmission::Rejected(CallRejection::Budget(dimension)));
            }
        }
        Some((row, group)) => {
            if !group.can_interpret(session.input_revision, session.control_revision) {
                return Err(invalid());
            }
            let (row, mut group) = if let Some(owner) = &reservation.adjustment_budget_group_id {
                let budget_row = desk_diagnose_core::future::boxed(|| async {
                    group_row::Entity::find()
                        .filter(group_row::Column::GroupId.eq(owner))
                        .filter(group_row::Column::RootConversationId.eq(root))
                        .one(txn)
                        .await
                })
                .await?
                .ok_or_else(invalid)?;
                let original = Box::new(decode_group(&budget_row)?);
                (budget_row, original)
            } else {
                (row, group)
            };
            if let Some((_, _, Some(previous))) = takeover {
                group
                    .budget
                    .settle(previous, Usage::default())
                    .map_err(|_| invalid())?;
            }
            if let Err(error) = group.budget.reserve(group.limits, upper) {
                return Ok(BudgetAdmission::Rejected(
                    CallRejection::from_reserve(error).ok_or_else(|| invalid())?,
                ));
            }
            group.version = group.version.checked_add(1).ok_or_else(|| invalid())?;
            desk_diagnose_core::future::boxed(|| async {
                replace_group_on(txn, &row, &group, now_ms).await
            })
            .await?;
        }
    }
    let mut record = reservation_row::ActiveModel {
        reservation_id: Set(reservation.reservation_id.clone()),
        root_conversation_id: Set(root.into()),
        group_id: Set(ledger_key.into()),
        conversation_id: Set(session.conversation_id.clone()),
        task_id: Set(None),
        operation_kind: Set(kind.as_str().into()),
        arguments_sha256: Set(arguments_sha256.into()),
        source_epoch: Set(i64::try_from(epoch).map_err(|_| invalid())?),
        input_revision: Set(i64::try_from(session.input_revision).map_err(|_| invalid())?),
        control_revision: Set(i64::try_from(session.control_revision).map_err(|_| invalid())?),
        planning_lease_token: Set(reservation
            .planning_lease_token
            .map(i64::try_from)
            .transpose()
            .map_err(|_| invalid())?),
        reservation_json: Set(serde_json::to_string(&reservation).map_err(|_| invalid())?),
        actual_json: Set(None),
        state: Set("reserved".into()),
        version: Set(1),
        created_at: Set(now_ms),
        settled_at: Set(None),
        ..Default::default()
    };
    if let Some((id, version, _)) = takeover {
        record.version = Set(version.checked_add(1).ok_or_else(|| invalid())?);
        let updated = reservation_row::Entity::update_many()
            .set(record)
            .filter(reservation_row::Column::Id.eq(id))
            .filter(reservation_row::Column::Version.eq(version))
            .filter(reservation_row::Column::ProviderReceiptId.is_null())
            .exec(txn)
            .await?;
        if updated.rows_affected != 1 {
            return Err(invalid());
        }
    } else {
        record.insert(txn).await?;
    }
    Ok(BudgetAdmission::Reserved(reservation))
}

/// Settlement records admitted usage after source pause/cancel or lease change;
/// it provides no planning authority. Unknown usage remains outstanding.
pub(crate) async fn settle_budget_on(
    txn: &DatabaseTransaction,
    reservation: &DelegationCallReservation,
    actual: Option<Usage>,
    now_ms: i64,
) -> Result<(), DbErr> {
    reservation.validate().map_err(|_| invalid())?;
    let row = reservation_row::Entity::find()
        .filter(reservation_row::Column::ReservationId.eq(&reservation.reservation_id))
        .one(txn)
        .await?
        .ok_or_else(|| invalid())?;
    if decode_reservation(&row)? != *reservation {
        return Err(invalid());
    }
    if row.state == "settled" {
        let settled: Usage =
            serde_json::from_str(row.actual_json.as_deref().ok_or_else(|| invalid())?)
                .map_err(|_| invalid())?;
        return if Some(settled) == actual {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    if actual.is_none() && row.state == "usage_unknown" {
        return Ok(());
    }
    if let Some(actual) = actual {
        let unstarted_model = actual == Usage::default()
            && reservation.kind != DelegationCallKind::Tool
            && row.provider_receipt_id.is_none();
        if (!unstarted_model
            && (actual.model_calls != reservation.upper.model_calls
                || actual.tool_calls != reservation.upper.tool_calls))
            || (reservation.kind == DelegationCallKind::Tool && actual.tokens != 0)
        {
            return Err(invalid());
        }
        // A subagent's quota counts calls, which its admission already
        // charged in full.
        if let CallLedger::Source { group_id, .. } = &reservation.ledger {
            let group_id = reservation
                .adjustment_budget_group_id
                .as_ref()
                .unwrap_or(group_id);
            let group_row = group_row::Entity::find()
                .filter(group_row::Column::GroupId.eq(group_id))
                .filter(group_row::Column::RootConversationId.eq(&reservation.root_conversation_id))
                .one(txn)
                .await?
                .ok_or_else(|| invalid())?;
            let mut group = decode_group(&group_row)?;
            group
                .budget
                .settle(reservation.upper, actual)
                .map_err(|_| invalid())?;
            group.version = group.version.checked_add(1).ok_or_else(|| invalid())?;
            replace_group_on(txn, &group_row, &group, now_ms).await?;
        }
    }
    let changed = reservation_row::Entity::update_many()
        .set(reservation_row::ActiveModel {
            state: Set(if actual.is_some() {
                "settled"
            } else {
                "usage_unknown"
            }
            .into()),
            actual_json: Set(actual
                .map(|usage| serde_json::to_string(&usage))
                .transpose()
                .map_err(|_| invalid())?),
            settled_at: Set(actual.map(|_| now_ms)),
            version: Set(row.version.checked_add(1).ok_or_else(|| invalid())?),
            ..Default::default()
        })
        .filter(reservation_row::Column::Id.eq(row.id))
        .filter(reservation_row::Column::Version.eq(row.version))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(invalid());
    }
    Ok(())
}

#[inline(never)]
fn group_projection(group: &DelegationGroup, now_ms: i64) -> Result<group_row::ActiveModel, DbErr> {
    Ok(group_row::ActiveModel {
        source_admission: Set(admission_label(group.source_admission).into()),
        source_epoch: Set(i64::try_from(group.source_epoch).map_err(|_| invalid())?),
        parent_input_revision: Set(
            i64::try_from(group.parent_input_revision).map_err(|_| invalid())?
        ),
        parent_control_revision: Set(
            i64::try_from(group.parent_control_revision).map_err(|_| invalid())?
        ),
        parent_active: Set(group.parent_active),
        state_json: Set(serde_json::to_string(group).map_err(|_| invalid())?),
        version: Set(i64::try_from(group.version).map_err(|_| invalid())?),
        updated_at: Set(now_ms),
        ..Default::default()
    })
}
