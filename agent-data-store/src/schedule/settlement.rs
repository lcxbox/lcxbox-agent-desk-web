//! Fenced finalization atomically settles the active slot and failure policy.
use super::{
    ScheduleStoreError, json,
    queue::database_now,
    session::{Finish, ScheduleHostStores},
};
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use desk_agent_protocol::schedule::{ScheduleSpec, ScheduledRunStatus};
use desk_diagnose_core::schedule::{
    due::periodic_next,
    lifecycle::{FailureState, settled_task_status},
    parse_json,
};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};

/// Unstarted work can expire safely; leased work must first be reconciled.
pub async fn expire_pending_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    run_id: &str,
) -> Result<Finish<run::Model>, ScheduleStoreError> {
    let now = database_now(txn).await?;
    let work = run::Entity::find()
        .filter(run::Column::RunId.eq(run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if work.failure_accounted && work.status == "missed" {
        return Ok(Finish::Rollback(work));
    }
    if !matches!(work.status.as_str(), "queued" | "waiting_device")
        || work.failure_accounted
        || work.start_deadline > now
        || work.started_at.is_some()
        || work.lease_owner.is_some()
        || work.lease_deadline.is_some()
    {
        return Err(ScheduleStoreError::Conflict);
    }
    let goal_conflict = host
        .active_goal_conflict(txn, &work.conversation_id, work.owner_user_id, None)
        .await?;
    let offline = work.status == "waiting_device" && !goal_conflict;
    let error = if goal_conflict {
        "active_goal_conflict"
    } else if offline {
        "device_offline_timeout"
    } else {
        "queue_timeout"
    };
    let history = open_settlement_scope(host, txn, run_id).await?;
    settle_on(
        host,
        txn,
        history.as_deref(),
        Settlement {
            work,
            now,
            outcome: ScheduledRunStatus::Missed,
            offline_timeout: offline,
            error_kind: Some(error.into()),
            result_ref: None,
        },
    )
    .await
    .map(Finish::Commit)
}

/// The terminal accounting of one occurrence.
pub struct Settlement {
    pub work: run::Model,
    pub now: i64,
    pub outcome: ScheduledRunStatus,
    pub offline_timeout: bool,
    pub error_kind: Option<String>,
    pub result_ref: Option<String>,
}

/// Opens the native-history scope a settlement captures. Every settlement
/// entry opens it before it locks the task row: the scope takes the owner
/// locks, which precede the conversation, task, session and run locks.
pub async fn open_settlement_scope<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    run_id: &str,
) -> Result<Option<Box<H::NativeScope>>, ScheduleStoreError> {
    let work = run::Entity::find()
        .filter(run::Column::RunId.eq(run_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let task = entity::Entity::find()
        .filter(entity::Column::ScheduleId.eq(&work.schedule_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    let actor = work.owner_user_id.to_string();
    Ok(desk_diagnose_core::future::boxed(|| {
        host.open_native_scope(txn, &actor, &task.target_device_id, &work.conversation_id)
    })
    .await?)
}

/// Runs of a task that actually started; `max_runs` counts only these.
pub async fn started_runs_on<C: ConnectionTrait>(
    txn: &C,
    schedule_id: &str,
) -> Result<u64, ScheduleStoreError> {
    Ok(run::Entity::find()
        .filter(run::Column::ScheduleId.eq(schedule_id))
        .filter(run::Column::StartedAt.is_not_null())
        .count(txn)
        .await?)
}

/// The published spec of a periodic conversation continuation, `None` for
/// every other task.
pub(crate) fn periodic_spec(
    task: &entity::Model,
) -> Result<Option<ScheduleSpec>, ScheduleStoreError> {
    if task.kind != "conversation_resume" {
        return Ok(None);
    }
    let spec = parse_json(&task.spec_json).map_err(|_| ScheduleStoreError::Invalid)?;
    Ok(spec.until.is_some().then_some(spec))
}

/// Settles the occurrence and its task in the caller's transaction; the
/// caller commits on success. Native history, opened by the caller before
/// it locked the task row, is captured last, after every original mutation.
pub async fn settle_on<C: ConnectionTrait, H: ScheduleHostStores<C>>(
    host: &H,
    txn: &C,
    history: Option<&H::NativeScope>,
    args: Settlement,
) -> Result<run::Model, ScheduleStoreError> {
    let Settlement {
        work,
        now,
        outcome,
        offline_timeout,
        error_kind,
        result_ref,
    } = args;
    let run_id = work.run_id.as_str();
    let task = entity::Entity::find()
        .filter(entity::Column::ScheduleId.eq(&work.schedule_id))
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if task.active_run_id.as_deref() != Some(run_id) {
        return Err(ScheduleStoreError::Conflict);
    }
    let mut failures: FailureState =
        serde_json::from_str(&task.failure_state_json).map_err(|_| ScheduleStoreError::Invalid)?;
    let applied = failures
        .settle(
            u64::try_from(work.recovery_epoch).map_err(|_| ScheduleStoreError::Invalid)?,
            outcome,
            offline_timeout,
        )
        .map_err(|_| ScheduleStoreError::Invalid)?;
    if !applied {
        return Err(ScheduleStoreError::Conflict);
    }
    let paused = !failures.pause_reasons.is_empty();
    // A periodic continuation never pauses: a pause reason ends it, and so
    // do its last allowed run and its end. The reason stays in its failure
    // state for display.
    let (task_status, next_run_at) = match periodic_spec(&task)? {
        Some(spec) => {
            let next = if paused {
                None
            } else {
                periodic_next(
                    &spec,
                    task.next_run_at,
                    started_runs_on(txn, &task.schedule_id).await?,
                    now,
                )
            };
            (
                settled_task_status(&task.status, false, next.is_some()),
                next,
            )
        }
        None => (
            settled_task_status(&task.status, paused, task.next_run_at.is_some()),
            if paused { None } else { task.next_run_at },
        ),
    };
    let changed = entity::Entity::update_many()
        .set(entity::ActiveModel {
            status: Set(task_status.into()),
            failure_state_json: Set(json(&failures)?),
            active_run_id: Set(None),
            next_run_at: Set(next_run_at),
            revision: Set(task
                .revision
                .checked_add(1)
                .ok_or(ScheduleStoreError::Invalid)?),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(entity::Column::Id.eq(task.id))
        .filter(entity::Column::Revision.eq(task.revision))
        .filter(entity::Column::ActiveRunId.eq(run_id))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let changed = run::Entity::update_many()
        .set(run::ActiveModel {
            status: Set(json(&outcome)?.trim_matches('"').into()),
            failure_accounted: Set(true),
            error_kind: Set(error_kind),
            result_ref: Set(result_ref),
            lease_deadline: Set(None),
            finished_at: Set(Some(now)),
            updated_at: Set(now),
            ..Default::default()
        })
        .filter(run::Column::Id.eq(work.id))
        .filter(run::Column::LeaseEpoch.eq(work.lease_epoch))
        .filter(run::Column::Status.eq(&work.status))
        .filter(run::Column::FailureAccounted.eq(false))
        .exec(txn)
        .await?;
    if changed.rows_affected != 1 {
        return Err(ScheduleStoreError::Conflict);
    }
    let result = run::Entity::find_by_id(work.id)
        .one(txn)
        .await?
        .ok_or(ScheduleStoreError::NotFound)?;
    if let Some(history) = history {
        desk_diagnose_core::future::boxed(|| host.capture_native_scope(txn, history)).await?;
    }
    Ok(result)
}
