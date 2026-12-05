//! Advisory dispatcher candidates; only a paired claim can authorize execution.
use super::ScheduleStoreError;
use super::queue::database_now;
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, ExprTrait, QueryFilter, QueryOrder,
    QuerySelect,
};

/// Recovery scans never requeue a started occurrence or grant a new lease.
pub async fn expired_continuation_candidates<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<run::Model>, ScheduleStoreError> {
    if after_id < 0 || !(1..=128).contains(&limit) {
        return Err(ScheduleStoreError::Invalid);
    }
    let now = database_now(db).await?;
    let tasks = Query::select()
        .column(entity::Column::ActiveRunId)
        .from(entity::Entity)
        .and_where(entity::Column::Kind.eq("conversation_resume"))
        .and_where(
            Expr::col((entity::Entity, entity::Column::OwnerUserId))
                .equals((run::Entity, run::Column::OwnerUserId)),
        )
        .to_owned();
    Ok(run::Entity::find()
        .filter(run::Column::Id.gt(after_id))
        .filter(run::Column::RunId.in_subquery(tasks))
        .filter(run::Column::OwnerUserId.gt(0))
        .filter(run::Column::Status.eq("running"))
        .filter(run::Column::StartedAt.is_not_null())
        .filter(run::Column::LeaseOwner.is_not_null())
        .filter(run::Column::LeaseDeadline.lte(now))
        .filter(run::Column::LeaseEpoch.gt(0))
        .filter(run::Column::Attempt.eq(1))
        .filter(run::Column::FinishedAt.is_null())
        .filter(run::Column::FailureAccounted.eq(false))
        .order_by_asc(run::Column::Id)
        .limit(limit)
        .all(db)
        .await?)
}

/// Started tasks are eligible only through their dedicated approval claim.
pub async fn fresh_task_candidates<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<run::Model>, ScheduleStoreError> {
    if after_id < 0 || !(1..=128).contains(&limit) {
        return Err(ScheduleStoreError::Invalid);
    }
    let now = database_now(db).await?;
    let tasks = Query::select()
        .column(entity::Column::ActiveRunId)
        .from(entity::Entity)
        .and_where(entity::Column::Kind.eq("fresh_task"))
        .and_where(entity::Column::Status.is_in(["active", "triggered", "paused"]))
        .and_where(
            Expr::col((entity::Entity, entity::Column::OwnerUserId))
                .equals((run::Entity, run::Column::OwnerUserId)),
        )
        .to_owned();
    let initial = Condition::all()
        .add(run::Column::Status.is_in(["queued", "waiting_device"]))
        .add(run::Column::StartedAt.is_null())
        .add(run::Column::LeaseOwner.is_null())
        .add(run::Column::LeaseEpoch.eq(0))
        .add(run::Column::Attempt.eq(0))
        .add(run::Column::StartDeadline.gt(now));
    let approval = Condition::all()
        .add(run::Column::Status.eq("awaiting_permission"))
        .add(run::Column::StartedAt.is_not_null())
        .add(run::Column::LeaseEpoch.gt(0))
        .add(run::Column::Attempt.eq(1))
        .add(
            Condition::any()
                .add(run::Column::ResultRef.starts_with("permission:"))
                .add(run::Column::ResultRef.starts_with("directory:")),
        );
    let children = Condition::all()
        .add(run::Column::Status.eq("awaiting_children"))
        .add(run::Column::StartedAt.is_not_null())
        .add(run::Column::Attempt.eq(1))
        .add(run::Column::LeaseEpoch.gt(0))
        .add(run::Column::LeaseOwner.is_null())
        .add(run::Column::ResultRef.starts_with("children:"));
    Ok(run::Entity::find()
        .filter(run::Column::Id.gt(after_id))
        .filter(run::Column::RunId.in_subquery(tasks))
        .filter(run::Column::OwnerUserId.gt(0))
        .filter(run::Column::LeaseDeadline.is_null())
        .filter(Condition::any().add(initial).add(approval).add(children))
        .filter(run::Column::CancelRequestedAt.is_null())
        .filter(run::Column::FinishedAt.is_null())
        .filter(run::Column::FailureAccounted.eq(false))
        .order_by_asc(run::Column::Id)
        .limit(limit)
        .all(db)
        .await?)
}

/// Scan all owners with a stable keyset cursor. Never reclaim started work:
/// an approval wait is eligible only for its dedicated decision claim.
/// This read neither takes a lease nor replaces live subject/policy checks.
pub async fn continuation_candidates<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
) -> Result<Vec<run::Model>, ScheduleStoreError> {
    if after_id < 0 || !(1..=128).contains(&limit) {
        return Err(ScheduleStoreError::Invalid);
    }
    let now = database_now(db).await?;
    let approval = Condition::all()
        .add(run::Column::Status.eq("awaiting_permission"))
        .add(run::Column::StartedAt.is_not_null())
        .add(run::Column::LeaseEpoch.gt(0))
        .add(run::Column::Attempt.eq(1))
        .add(run::Column::ResultRef.starts_with("permission:"));
    Ok(continuation_runs()
        .filter(run::Column::Id.gt(after_id))
        .filter(Condition::any().add(unstarted(now)).add(approval))
        .order_by_asc(run::Column::Id)
        .limit(limit)
        .all(db)
        .await?)
}

/// The first unstarted continuation of `conversation` that fell due by
/// `now`. A goal tries it between two of its segments, through the ordinary
/// dispatch; this read claims nothing.
pub async fn due_resume_candidate_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    now: i64,
) -> Result<Option<run::Model>, ScheduleStoreError> {
    Ok(continuation_runs()
        .filter(run::Column::ConversationId.eq(conversation))
        .filter(unstarted(now))
        .filter(run::Column::ScheduledAt.lte(now))
        .order_by_asc(run::Column::Id)
        .one(db)
        .await?)
}

/// Continuations of `conversation` with a slot due by `now` and no run yet;
/// each is materialized through its revision CAS.
pub async fn due_resume_tasks_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    now: i64,
) -> Result<Vec<entity::Model>, ScheduleStoreError> {
    Ok(entity::Entity::find()
        .filter(entity::Column::Kind.eq("conversation_resume"))
        .filter(entity::Column::SourceConversationId.eq(conversation))
        .filter(entity::Column::Status.eq("active"))
        .filter(entity::Column::ActiveRunId.is_null())
        .filter(entity::Column::NextRunAt.lte(now))
        .order_by_asc(entity::Column::Id)
        .all(db)
        .await?)
}

/// Open runs of active conversation continuations that no lease holds.
fn continuation_runs() -> sea_orm::Select<run::Entity> {
    let tasks = Query::select()
        .column(entity::Column::ActiveRunId)
        .from(entity::Entity)
        .and_where(entity::Column::Kind.eq("conversation_resume"))
        .and_where(entity::Column::Status.is_in(["active", "triggered", "paused"]))
        .and_where(
            Expr::col((entity::Entity, entity::Column::OwnerUserId))
                .equals((run::Entity, run::Column::OwnerUserId)),
        )
        .to_owned();
    run::Entity::find()
        .filter(run::Column::OwnerUserId.gt(0))
        .filter(run::Column::RunId.in_subquery(tasks))
        .filter(run::Column::CancelRequestedAt.is_null())
        .filter(run::Column::FinishedAt.is_null())
        .filter(run::Column::FailureAccounted.eq(false))
        .filter(run::Column::LeaseDeadline.is_null())
}

/// A run that has not started and can still start.
fn unstarted(now: i64) -> Condition {
    Condition::all()
        .add(run::Column::Status.is_in(["queued", "waiting_device"]))
        .add(run::Column::StartedAt.is_null())
        .add(run::Column::LeaseOwner.is_null())
        .add(run::Column::LeaseEpoch.eq(0))
        .add(run::Column::Attempt.eq(0))
        .add(run::Column::StartDeadline.gt(now))
}
