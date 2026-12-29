//! Task quotas are reserved with current authority in the caller's dispatch transaction.
use super::authority::{
    CurrentDelegationSourceAuthority, CurrentTaskAuthority, authority_now, lock_run_authority,
};
use super::{ScheduleStoreError, json, key, valid_digest};
use crate::entity::{agent_schedule as entity, agent_task_budget_reservation as ledger};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QuerySelect,
    Set, sea_query::Expr,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskBudgetKind {
    ToolCall,
    ModelTokens,
}
impl TaskBudgetKind {
    fn name(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ModelTokens => "model_tokens",
        }
    }
}

/// Server-derived request. Input digest binds the original exact tool/model request,
/// and units are one tool call or a conservative model token upper bound.
pub struct TaskBudgetRequest<'a> {
    pub owner: i32,
    pub device: &'a str,
    pub run_id: &'a str,
    pub node: &'a str,
    pub lease_epoch: i64,
    pub kind: TaskBudgetKind,
    pub logical_key: &'a str,
    pub input_sha256: &'a str,
    pub units: u64,
}

/// The reservation id is the unique identity of one budgeted call in a run.
fn reservation_id(run: &str, kind: &str, logical_key: &str) -> Result<String, ScheduleStoreError> {
    key(logical_key)?;
    Ok(desk_diagnose_core::native_ids::stable(
        desk_diagnose_core::native_ids::Kind::TaskBudgetReservation,
        &(run, kind, logical_key),
    ))
}

async fn insert<C: ConnectionTrait>(
    txn: &C,
    authority: &CurrentTaskAuthority,
    kind: &str,
    logical_key: &str,
    input: Option<&str>,
    units: i64,
) -> Result<ledger::Model, ScheduleStoreError> {
    let id = reservation_id(&authority.run().run_id, kind, logical_key)?;
    ledger::Entity::insert(ledger::ActiveModel {
        reservation_id: Set(id.clone()),
        schedule_id: Set(authority.provenance().schedule_id.clone()),
        run_id: Set(authority.run().run_id.clone()),
        owner_user_id: Set(authority.run().owner_user_id),
        kind: Set(kind.into()),
        exception_grant_id: Set(None),
        utc_day: Set(authority.verified_at().div_euclid(86_400_000)),
        logical_key: Set(logical_key.into()),
        input_sha256: Set(input.map(str::to_owned)),
        authority_json: Set(json(authority.provenance())?),
        reserved_units: Set(units),
        charged_units: Set(units),
        state: Set("reserved".into()),
        settled_receipt_id: Set(None),
        version: Set(1),
        created_at: Set(authority.verified_at()),
        settled_at: Set(None),
        ..Default::default()
    })
    .exec_without_returning(txn)
    .await?;
    ledger::Entity::find()
        .filter(ledger::Column::ReservationId.eq(id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)
}

pub fn authority_of(
    row: &ledger::Model,
) -> Result<desk_agent_protocol::capability_grant::TaskGrantProvenance, ScheduleStoreError> {
    serde_json::from_str(&row.authority_json).map_err(|_| ScheduleStoreError::Invalid)
}

fn validate_row(row: &ledger::Model) -> Result<(), ScheduleStoreError> {
    if !matches!(row.kind.as_str(), "tool_call" | "model_tokens" | "run") {
        return Err(ScheduleStoreError::Invalid);
    }
    if let Some(grant) = &row.exception_grant_id {
        if row.kind != "tool_call" {
            return Err(ScheduleStoreError::Invalid);
        }
        key(grant)?;
    }
    if row.reservation_id != reservation_id(&row.run_id, &row.kind, &row.logical_key)?
        || (row.kind == "run") != row.input_sha256.is_none()
        || row
            .input_sha256
            .as_deref()
            .is_some_and(|value| !valid_digest(value))
        || authority_of(row).is_err()
        || row.reserved_units <= 0
        || row.charged_units < 0
        || !matches!(row.kind.as_str(), "run" | "tool_call" | "model_tokens")
    {
        return Err(ScheduleStoreError::Invalid);
    }
    let valid_state = match row.state.as_str() {
        "reserved" => {
            row.version == 1
                && row.charged_units == row.reserved_units
                && row.settled_receipt_id.is_none()
                && row.settled_at.is_none()
        }
        "settled" | "overrun" => {
            row.kind == "model_tokens"
                && row.version == 2
                && row
                    .settled_receipt_id
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
                && row.settled_at.is_some_and(|at| at >= row.created_at)
                && ((row.state == "settled" && row.charged_units <= row.reserved_units)
                    || (row.state == "overrun" && row.charged_units > row.reserved_units))
        }
        _ => false,
    };
    if !valid_state || (row.kind != "model_tokens" && row.reserved_units != 1) {
        return Err(ScheduleStoreError::Invalid);
    }
    Ok(())
}

/// Reserve one UTC-day occurrence without allocating a model/tool call.
/// The caller holds the current task fence and must roll back on any error.
pub async fn reserve_run_budget<C: ConnectionTrait>(
    txn: &C,
    authority: &CurrentTaskAuthority,
) -> Result<(), ScheduleStoreError> {
    let base = ledger::Entity::find()
        .filter(ledger::Column::RunId.eq(&authority.run().run_id))
        .filter(ledger::Column::OwnerUserId.eq(authority.run().owner_user_id));
    let run_id = reservation_id(authority.run().run_id.as_str(), "run", "run")?;
    if let Some(existing) = base
        .clone()
        .filter(ledger::Column::ReservationId.eq(run_id))
        .one(txn)
        .await?
    {
        validate_row(&existing)?;
        if existing.schedule_id != authority.provenance().schedule_id
            || existing.input_sha256.is_some()
            || authority_of(&existing)? != *authority.provenance()
        {
            return Err(ScheduleStoreError::Conflict);
        }
    } else {
        if base.clone().count(txn).await? > 0 {
            return Err(ScheduleStoreError::Invalid);
        }
        let count = ledger::Entity::find()
            .filter(ledger::Column::ScheduleId.eq(&authority.provenance().schedule_id))
            .filter(ledger::Column::Kind.eq("run"))
            .filter(ledger::Column::UtcDay.eq(authority.verified_at().div_euclid(86_400_000)))
            .count(txn)
            .await?;
        if count >= u64::from(authority.definition().budget.max_runs_per_utc_day) {
            return Err(ScheduleStoreError::BudgetExceeded);
        }
        insert(txn, authority, "run", "run", None, 1).await?;
    }
    Ok(())
}

/// This joins run admission, call allocation and the current parent fence. It is NOT
/// send authorization. The caller must add policy/input checks and the exact grant/work
/// reservation before commit, and roll back the entire transaction on any error.
pub async fn reserve_task_budget<C: ConnectionTrait>(
    txn: &C,
    request: &TaskBudgetRequest<'_>,
) -> Result<ledger::Model, ScheduleStoreError> {
    let authority = lock_run_authority(
        txn,
        request.owner,
        request.device,
        request.run_id,
        request.node,
        request.lease_epoch,
    )
    .await?;
    reserve_budget_for_authority_on(txn, &authority, request).await
}

/// Uses only the original occurrence's model quota. A source authority is
/// deliberately ineligible for automatic task grants and tool dispatch.
pub async fn reserve_delegation_model_budget_on<C: ConnectionTrait>(
    txn: &C,
    authority: &CurrentDelegationSourceAuthority,
    logical_key: &str,
    input_sha256: &str,
    units: u64,
) -> Result<ledger::Model, ScheduleStoreError> {
    let request = TaskBudgetRequest {
        owner: authority.run().owner_user_id,
        device: &authority.definition().target_device_id,
        run_id: &authority.provenance().scheduled_run_id,
        node: "",
        lease_epoch: 0,
        kind: TaskBudgetKind::ModelTokens,
        logical_key,
        input_sha256,
        units,
    };
    let reservation =
        reserve_budget_for_authority_on(txn, authority.budget_authority(), &request).await?;
    let now = authority_now(txn).await?;
    if now < authority.verified_at() || now >= authority.deadline_ms() {
        return Err(ScheduleStoreError::Conflict);
    }
    Ok(reservation)
}

/// Atomically resize/rebind an unstarted delegated model budget reservation
/// during steering takeover without releasing or creating a fake settlement.
pub async fn migrate_delegation_model_budget_on<C: ConnectionTrait>(
    txn: &C,
    authority: &CurrentDelegationSourceAuthority,
    existing_reservation_id: &str,
    input_sha256: &str,
    units: u64,
) -> Result<ledger::Model, ScheduleStoreError> {
    if !valid_digest(input_sha256) || units == 0 {
        return Err(ScheduleStoreError::Invalid);
    }
    let new_units = i64::try_from(units).map_err(|_| ScheduleStoreError::Invalid)?;
    let owner = authority.run().owner_user_id;
    let run_id = &authority.provenance().scheduled_run_id;
    let base = ledger::Entity::find()
        .filter(ledger::Column::RunId.eq(run_id))
        .filter(ledger::Column::OwnerUserId.eq(owner));
    if base
        .clone()
        .filter(ledger::Column::State.eq("overrun"))
        .count(txn)
        .await?
        > 0
    {
        return Err(ScheduleStoreError::BudgetExceeded);
    }
    reserve_run_budget(txn, authority.budget_authority()).await?;
    let existing = base
        .clone()
        .filter(ledger::Column::ReservationId.eq(existing_reservation_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    validate_row(&existing)?;
    if existing.kind != "model_tokens"
        || existing.state != "reserved"
        || existing.settled_receipt_id.is_some()
        || existing.settled_at.is_some()
        || existing.schedule_id != authority.provenance().schedule_id
        || authority_of(&existing)? != *authority.provenance()
    {
        return Err(ScheduleStoreError::Conflict);
    }
    let query = base.filter(ledger::Column::Kind.eq("model_tokens"));
    if query
        .clone()
        .filter(ledger::Column::ChargedUnits.lt(0))
        .count(txn)
        .await?
        > 0
        || query
            .clone()
            .filter(ledger::Column::State.eq("reserved"))
            .filter(
                Expr::col(ledger::Column::ChargedUnits)
                    .ne(Expr::col(ledger::Column::ReservedUnits)),
            )
            .count(txn)
            .await?
            > 0
    {
        return Err(ScheduleStoreError::Invalid);
    }
    let used_other = query
        .filter(ledger::Column::Id.ne(existing.id))
        .select_only()
        .column_as(
            Expr::col(ledger::Column::ChargedUnits)
                .sum()
                .cast_as("BIGINT"),
            "used",
        )
        .into_tuple::<Option<i64>>()
        .one(txn)
        .await?
        .flatten()
        .unwrap_or(0);
    let maximum = authority.definition().budget.max_model_tokens_per_run;
    if used_other < 0
        || u64::try_from(used_other)
            .ok()
            .and_then(|v| v.checked_add(units))
            .is_none_or(|v| v > maximum)
    {
        return Err(ScheduleStoreError::BudgetExceeded);
    }
    let next_version = existing
        .version
        .checked_add(1)
        .ok_or(ScheduleStoreError::Invalid)?;
    let changed = ledger::Entity::update_many()
        .col_expr(
            ledger::Column::InputSha256,
            Expr::value(Some(input_sha256.to_owned())),
        )
        .col_expr(ledger::Column::ReservedUnits, Expr::value(new_units))
        .col_expr(ledger::Column::ChargedUnits, Expr::value(new_units))
        .col_expr(ledger::Column::Version, Expr::value(next_version))
        .filter(ledger::Column::Id.eq(existing.id))
        .filter(ledger::Column::Version.eq(existing.version))
        .filter(ledger::Column::State.eq("reserved"))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let now = authority_now(txn).await?;
    if now < authority.verified_at() || now >= authority.deadline_ms() {
        return Err(ScheduleStoreError::Conflict);
    }
    ledger::Entity::find_by_id(existing.id)
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)
}

async fn reserve_budget_for_authority_on<C: ConnectionTrait>(
    txn: &C,
    authority: &CurrentTaskAuthority,
    request: &TaskBudgetRequest<'_>,
) -> Result<ledger::Model, ScheduleStoreError> {
    key(request.logical_key)?;
    if !valid_digest(request.input_sha256)
        || request.units == 0
        || (request.kind == TaskBudgetKind::ToolCall && request.units != 1)
    {
        return Err(ScheduleStoreError::Invalid);
    }
    let units = i64::try_from(request.units).map_err(|_| ScheduleStoreError::Invalid)?;
    let base = ledger::Entity::find()
        .filter(ledger::Column::RunId.eq(request.run_id))
        .filter(ledger::Column::OwnerUserId.eq(request.owner));
    if base
        .clone()
        .filter(ledger::Column::State.eq("overrun"))
        .count(txn)
        .await?
        > 0
    {
        return Err(ScheduleStoreError::BudgetExceeded);
    }
    let id = reservation_id(request.run_id, request.kind.name(), request.logical_key)?;
    let existing_call = base
        .clone()
        .filter(ledger::Column::ReservationId.eq(id))
        .one(txn)
        .await?;
    reserve_run_budget(txn, authority).await?;
    if let Some(existing) = existing_call {
        validate_row(&existing)?;
        if existing.schedule_id != authority.provenance().schedule_id
            || existing.input_sha256.as_deref() != Some(request.input_sha256)
            || existing.reserved_units != units
            || authority_of(&existing)? != *authority.provenance()
        {
            return Err(ScheduleStoreError::Conflict);
        }
        return Ok(existing);
    }
    let query = base.filter(ledger::Column::Kind.eq(request.kind.name()));
    // Corrupt negative or undercharged pending rows must not manufacture budget.
    if query
        .clone()
        .filter(ledger::Column::ChargedUnits.lt(0))
        .count(txn)
        .await?
        > 0
        || query
            .clone()
            .filter(ledger::Column::State.eq("reserved"))
            .filter(
                Expr::col(ledger::Column::ChargedUnits)
                    .ne(Expr::col(ledger::Column::ReservedUnits)),
            )
            .count(txn)
            .await?
            > 0
    {
        return Err(ScheduleStoreError::Invalid);
    }
    let used = query
        .select_only()
        .column_as(
            Expr::col(ledger::Column::ChargedUnits)
                .sum()
                .cast_as("BIGINT"),
            "used",
        )
        .into_tuple::<Option<i64>>()
        .one(txn)
        .await?
        .flatten()
        .unwrap_or(0);
    let maximum = match request.kind {
        TaskBudgetKind::ToolCall => u64::from(authority.definition().budget.max_calls_per_run),
        TaskBudgetKind::ModelTokens => authority.definition().budget.max_model_tokens_per_run,
    };
    if used < 0
        || u64::try_from(used)
            .ok()
            .and_then(|v| v.checked_add(request.units))
            .is_none_or(|v| v > maximum)
    {
        return Err(ScheduleStoreError::BudgetExceeded);
    }
    insert(
        txn,
        authority,
        request.kind.name(),
        request.logical_key,
        Some(request.input_sha256),
        units,
    )
    .await
}

/// Only the trusted model receipt path supplies actual usage. Late receipts can settle
/// after cancellation/revocation; they never restore authority or reopen a run.
pub async fn settle_task_model_budget<C: ConnectionTrait>(
    txn: &C,
    owner: i32,
    run_id: &str,
    id: &str,
    actual_units: u64,
    receipt_id: &str,
) -> Result<ledger::Model, ScheduleStoreError> {
    if receipt_id.is_empty() {
        return Err(ScheduleStoreError::Invalid);
    }
    let actual = i64::try_from(actual_units).map_err(|_| ScheduleStoreError::Invalid)?;
    let row = ledger::Entity::find()
        .filter(ledger::Column::ReservationId.eq(id))
        .filter(ledger::Column::OwnerUserId.eq(owner))
        .filter(ledger::Column::RunId.eq(run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    validate_row(&row)?;
    if row.kind != "model_tokens" {
        return Err(ScheduleStoreError::Invalid);
    }
    if row.state != "reserved" {
        if row.charged_units == actual && row.settled_receipt_id.as_deref() == Some(receipt_id) {
            return Ok(row);
        }
        return Err(ScheduleStoreError::Conflict);
    }
    let task = entity::Entity::find()
        .filter(entity::Column::ScheduleId.eq(&row.schedule_id))
        .filter(entity::Column::OwnerUserId.eq(owner))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let touched = entity::Entity::update_many()
        .set(entity::ActiveModel {
            revision: Set(task
                .revision
                .checked_add(1)
                .ok_or(ScheduleStoreError::Invalid)?),
            ..Default::default()
        })
        .filter(entity::Column::Id.eq(task.id))
        .filter(entity::Column::Revision.eq(task.revision))
        .exec(txn)
        .await?;
    if touched.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let changed = ledger::Entity::update_many()
        .set(ledger::ActiveModel {
            charged_units: Set(actual),
            state: Set(if actual > row.reserved_units {
                "overrun"
            } else {
                "settled"
            }
            .into()),
            settled_receipt_id: Set(Some(receipt_id.into())),
            version: Set(2),
            settled_at: Set(Some(authority_now(txn).await?)),
            ..Default::default()
        })
        .filter(ledger::Column::Id.eq(row.id))
        .filter(ledger::Column::Version.eq(row.version))
        .filter(ledger::Column::State.eq("reserved"))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    ledger::Entity::find_by_id(row.id)
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)
}
