//! Durable call-cost reservations; control receipts use a separate operation kind.
use super::*;
#[cfg(test)]
use crate::config::connection::DatabaseTransaction;
use crate::entity::agent_delegation_reservation as reservation_row;
use desk_diagnose_core::subagent::reservation::CallRejection;
use desk_diagnose_core::subagent::{
    budget::Usage,
    reservation::{CallLedger, DelegationCallKind, DelegationCallReservation, ReviewCallAuthority},
};
use sea_orm::ActiveModelTrait;

use desk_agent_data_store::delegation_budget::ledger_columns;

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
            || !same_ledger_identity(&existing.ledger, &reservation.ledger)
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

fn same_ledger_identity(left: &CallLedger, right: &CallLedger) -> bool {
    match (left, right) {
        (
            CallLedger::Source {
                group_id: left_group,
                source_epoch: left_epoch,
                ..
            },
            CallLedger::Source {
                group_id: right_group,
                source_epoch: right_epoch,
                ..
            },
        ) => left_group == right_group && left_epoch == right_epoch,
        (
            CallLedger::SubAgent {
                subagent_id: left_id,
                activation: left_act,
            },
            CallLedger::SubAgent {
                subagent_id: right_id,
                activation: right_act,
            },
        ) => left_id == right_id && left_act == right_act,
        _ => false,
    }
}
