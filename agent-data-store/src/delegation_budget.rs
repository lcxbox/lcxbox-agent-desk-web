//! Reservation identity, group accounting and late settlement for both hosts.
use crate::{
    delegation_group::{admission_label, decode_group},
    entity::{
        agent_delegation_group as group_row, agent_delegation_reservation as reservation_row,
    },
};
use desk_diagnose_core::subagent::{
    budget::Usage,
    group::DelegationGroup,
    reservation::{CallLedger, CallRejection, DelegationCallKind, DelegationCallReservation},
};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set};

/// Explicit settlement outcome for a delegated budget reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetSettlement {
    Known(Usage),
    Unknown,
    SpeculativeAborted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetAdmission {
    Rejected(CallRejection),
    Reserved(DelegationCallReservation),
    /// A replay cannot admit another physical call. The host retrieves the
    /// original call ledger/result or creates a separately charged retry identity.
    AlreadyReserved(DelegationCallReservation),
    Settled(DelegationCallReservation, Usage),
}

/// The text stays generic for callers; the log names the rejecting check.
#[track_caller]
fn invalid() -> DbErr {
    let location = std::panic::Location::caller();
    log::warn!(
        "[subagent-store] rejected at {}:{}",
        location.file(),
        location.line()
    );
    DbErr::Custom("the subagent is unavailable or changed".into())
}

/// The ledger's storage columns: its key and its epoch (the source epoch,
/// or the subagent's activation).
pub fn ledger_columns(ledger: &CallLedger) -> (&str, u64) {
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

pub fn decode_reservation(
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

pub async fn replace_group_on<C: ConnectionTrait>(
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

/// Settlement records admitted usage after source pause/cancel or lease change;
/// it provides no planning authority. Unknown usage remains outstanding.
pub async fn settle_budget_on<C: ConnectionTrait + sea_orm::TransactionSession>(
    txn: &C,
    reservation: &DelegationCallReservation,
    settlement: BudgetSettlement,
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
    let speculative_aborted = matches!(settlement, BudgetSettlement::SpeculativeAborted);
    if speculative_aborted && reservation.kind == DelegationCallKind::Tool {
        return Err(invalid());
    }
    let actual = match settlement {
        BudgetSettlement::Known(usage) => Some(usage),
        BudgetSettlement::Unknown => None,
        BudgetSettlement::SpeculativeAborted => Some(Usage::default()),
    };
    if row.state == "settled" {
        let settled: Usage =
            serde_json::from_str(row.actual_json.as_deref().ok_or_else(|| invalid())?)
                .map_err(|_| invalid())?;
        return if actual == Some(settled) {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    if matches!(settlement, BudgetSettlement::Unknown) && row.state == "usage_unknown" {
        return Ok(());
    }
    if let Some(actual) = actual {
        let unstarted_model = !speculative_aborted
            && actual == Usage::default()
            && reservation.kind != DelegationCallKind::Tool
            && row.provider_receipt_id.is_none();
        if (!speculative_aborted
            && !unstarted_model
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_table::EntityTableExt;
    use sea_orm::{ActiveModelTrait, Database, Schema, SqlErr};

    #[tokio::test]
    async fn reservations_and_non_null_provider_receipts_are_independently_unique() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute(&Schema::new(db.get_database_backend()).entity_table(reservation_row::Entity))
            .await
            .unwrap();
        let row = |id: &str, receipt: Option<&str>| reservation_row::ActiveModel {
            reservation_id: Set(id.into()),
            root_conversation_id: Set("root".into()),
            group_id: Set("group".into()),
            conversation_id: Set("conversation".into()),
            operation_kind: Set("model".into()),
            arguments_sha256: Set("args".into()),
            source_epoch: Set(1),
            input_revision: Set(1),
            control_revision: Set(1),
            reservation_json: Set("{}".into()),
            state: Set("reserved".into()),
            provider_receipt_id: Set(receipt.map(str::to_owned)),
            provider_receipt_kind: Set(receipt.map(|_| "oss_model_egress".into())),
            provider_started_at_ms: Set(receipt.map(|_| 1)),
            version: Set(1),
            created_at: Set(1),
            ..Default::default()
        };
        row("first", None).insert(&db).await.unwrap();
        row("second", None).insert(&db).await.unwrap();
        row("third", Some("receipt")).insert(&db).await.unwrap();
        for conflict in [row("first", Some("new")), row("fourth", Some("receipt"))] {
            let error = conflict.insert(&db).await.unwrap_err();
            assert!(
                matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn speculative_aborted_releases_with_provider_receipt_and_known_zero_still_fails() {
        use desk_diagnose_core::subagent::{
            DelegationSource,
            budget::{Allowance, BudgetLedger, DelegationLimits},
            group::{DelegationGroup, SourceAdmission},
        };
        use sea_orm::TransactionTrait;

        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(&schema.entity_table(group_row::Entity))
            .await
            .unwrap();
        db.execute(&schema.entity_table(reservation_row::Entity))
            .await
            .unwrap();

        let upper = Usage {
            model_calls: 1,
            tool_calls: 0,
            tokens: 500,
        };
        let limits = DelegationLimits {
            total: Allowance {
                model_calls: 4,
                tool_calls: 4,
                tokens: Some(2_000),
            },
            max_context_tokens: desk_diagnose_core::MIN_MODEL_CONTEXT_TOKENS as u64,
        };
        let mut group = DelegationGroup {
            group_id: "group-1".into(),
            root_conversation_id: "root-1".into(),
            actor_id: "actor".into(),
            device_id: "device".into(),
            source: DelegationSource::UserInput { input_revision: 1 },
            source_admission: SourceAdmission::Open,
            source_epoch: 1,
            parent_input_revision: 1,
            parent_control_revision: 1,
            parent_active: true,
            limits,
            budget: BudgetLedger::default(),
            version: 1,
        };
        group.budget.reserve(limits, upper).unwrap();
        group_row::ActiveModel {
            group_id: Set(group.group_id.clone()),
            root_conversation_id: Set(group.root_conversation_id.clone()),
            actor_id: Set("actor".into()),
            device_id: Set("device".into()),
            source_admission: Set(admission_label(group.source_admission).into()),
            source_epoch: Set(1),
            parent_input_revision: Set(1),
            parent_control_revision: Set(1),
            parent_active: Set(true),
            state_json: Set(serde_json::to_string(&group).unwrap()),
            creation_envelope_json: Set("{}".into()),
            model_binding_json: Set("{}".into()),
            version: Set(1),
            created_at: Set(10),
            updated_at: Set(10),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        let reservation = DelegationCallReservation {
            reservation_id: "res-spec-1".into(),
            logical_call_id: "model:turn-1:1".into(),
            root_conversation_id: "root-1".into(),
            conversation_id: "root-1".into(),
            adjustment_budget_group_id: None,
            ledger: CallLedger::Source {
                group_id: "group-1".into(),
                source_epoch: 1,
                source_goal_upper: None,
            },
            kind: DelegationCallKind::Model,
            arguments_sha256: "a".repeat(64),
            input_revision: 1,
            control_revision: 1,
            planning_lease_token: Some(1),
            review_authority: None,
            upper,
        };
        reservation_row::ActiveModel {
            reservation_id: Set(reservation.reservation_id.clone()),
            root_conversation_id: Set(reservation.root_conversation_id.clone()),
            group_id: Set("group-1".into()),
            conversation_id: Set(reservation.conversation_id.clone()),
            operation_kind: Set("model".into()),
            arguments_sha256: Set(reservation.arguments_sha256.clone()),
            source_epoch: Set(1),
            input_revision: Set(1),
            control_revision: Set(1),
            planning_lease_token: Set(Some(1)),
            reservation_json: Set(serde_json::to_string(&reservation).unwrap()),
            state: Set("reserved".into()),
            provider_receipt_id: Set(Some("receipt-1".into())),
            provider_receipt_kind: Set(Some("oss_model_egress".into())),
            provider_started_at_ms: Set(Some(20)),
            version: Set(1),
            created_at: Set(10),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();

        // Known(Usage::default()) with a provider receipt still fails.
        let txn = db.begin().await.unwrap();
        assert!(
            settle_budget_on(
                &txn,
                &reservation,
                BudgetSettlement::Known(Usage::default()),
                30
            )
            .await
            .is_err()
        );
        txn.rollback().await.unwrap();

        // SpeculativeAborted releases full reservation and preserves receipt metadata.
        let txn = db.begin().await.unwrap();
        settle_budget_on(&txn, &reservation, BudgetSettlement::SpeculativeAborted, 30)
            .await
            .unwrap();
        // Idempotent replay succeeds.
        settle_budget_on(&txn, &reservation, BudgetSettlement::SpeculativeAborted, 31)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let saved_row = reservation_row::Entity::find()
            .filter(reservation_row::Column::ReservationId.eq("res-spec-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_row.state, "settled");
        assert_eq!(saved_row.provider_receipt_id.as_deref(), Some("receipt-1"));
        assert_eq!(
            saved_row.provider_receipt_kind.as_deref(),
            Some("oss_model_egress")
        );
        assert_eq!(saved_row.provider_started_at_ms, Some(20));

        let saved_group = group_row::Entity::find()
            .filter(group_row::Column::GroupId.eq("group-1"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let decoded_group = decode_group(&saved_group).unwrap();
        assert_eq!(decoded_group.budget.outstanding, Usage::default());
        assert_eq!(decoded_group.budget.charged, Usage::default());
    }
}
