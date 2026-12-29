//! Usage-retention configuration for the OSS signal server.
//!
//! The portable signal server is single-node and single-account, so there is
//! exactly one file-owned retention configuration. It controls how many days of
//! `turn_usage_hourly` rollups and idle AI diagnosis
//! conversations are kept before the cleanup loop deletes them.
//!
//! Unlike the manager's cluster-shared config (optimistic-concurrency `revision`
//! for multi-instance safety), the signal server never runs multi-instance, so
//! writes are plain last-write-wins updates to the configuration file —
//! no revision, no conflict semantics.

use crate::config::connection::DatabaseConnection;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use std::time::Duration;

#[cfg(test)]
use sea_orm::ActiveValue::Set;
use sea_orm::prelude::DateTimeUtc;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    QueryTrait, Statement, Value,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::entity::{
    agent_action_item, agent_approval_delegation, agent_capability_dispatch_outbox,
    agent_capability_grant, agent_exec_task, agent_goal_open_request, agent_goal_run,
    agent_grant_reservation, agent_run_event, agent_schedule, agent_session,
};
use desk_diagnose_core::session_reclaim::{TERMINAL_GOAL_STATUS_CODES, session_reclaim_blockers};

/// Legacy undispatched action statuses that provably never left the server.
pub(crate) const STATUS_AWAITING_APPROVAL: &str = "awaiting_approval";
pub(crate) const STATUS_APPROVED: &str = "approved";
pub(crate) const STATUS_CLAIMED: &str = "claimed";
pub(crate) const STATUS_DISPATCHED: &str = "dispatched";
pub(crate) const STATUS_UNKNOWN: &str = "unknown";
pub(crate) const STATUS_CANCELLED: &str = "cancelled";

/// Action work whose outcome is still being reconciled keeps its session and
/// evidence, matching Manager's reclaim rule.
pub(crate) const UNRESOLVED_ACTION_STATES: [&str; 12] = [
    STATUS_AWAITING_APPROVAL,
    STATUS_APPROVED,
    STATUS_CLAIMED,
    STATUS_DISPATCHED,
    STATUS_UNKNOWN,
    crate::capability_grant_store::CAPABILITY_WORK_PREPARED,
    crate::capability_grant_store::CAPABILITY_WORK_INTENT_RECORDED,
    crate::capability_grant_store::CAPABILITY_WORK_DISPATCHING,
    crate::capability_grant_store::CAPABILITY_WORK_OUTCOME_UNKNOWN,
    crate::agent_background_task_store::BACKGROUND_STATUS_RUNNING,
    crate::agent_background_task_store::BACKGROUND_STATUS_CANCEL_REQUESTED,
    crate::agent_background_task_store::BACKGROUND_STATUS_UNKNOWN,
];

/// Exec tasks that were dispatched and have no recorded result yet.
pub(crate) const UNRESOLVED_EXEC_STATES: [&str; 3] = [
    crate::agent_exec_store::STATUS_DISPATCHING,
    crate::agent_exec_store::STATUS_RUNNING,
    crate::agent_exec_store::STATUS_UNKNOWN,
];

/// Conversation timer states that still expect to run.
const LIVE_TIMER_STATES: [&str; 4] = ["pending_review", "active", "triggered", "paused"];

/// Default retention window (days) when no file section has been written yet.
pub const DEFAULT_RETENTION_DAYS: u32 = 30;
/// Smallest accepted retention window (days).
pub const MIN_RETENTION_DAYS: u32 = 1;
/// Largest accepted retention window (days) — ~27 years, a sane fat-finger guard.
pub const MAX_RETENTION_DAYS: u32 = 10_000;

/// Usage-retention windows, one per rollup family, in whole days.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UsageRetentionConfig {
    /// Retention window for TURN traffic rollups (`turn_usage_hourly`), in days.
    pub turn_days: u32,
    /// Idle retention window for AI diagnosis conversations, in days.
    pub agent_session_days: u32,
}

impl Default for UsageRetentionConfig {
    fn default() -> Self {
        Self {
            turn_days: DEFAULT_RETENTION_DAYS,
            agent_session_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

impl UsageRetentionConfig {
    /// Reject out-of-range windows before persisting.
    pub fn validate(&self) -> Result<(), String> {
        for (label, days) in [
            ("turn_days", self.turn_days),
            ("agent_session_days", self.agent_session_days),
        ] {
            if days < MIN_RETENTION_DAYS {
                return Err(format!(
                    "{label} must be at least {MIN_RETENTION_DAYS} day(s)"
                ));
            }
            if days > MAX_RETENTION_DAYS {
                return Err(format!("{label} must be at most {MAX_RETENTION_DAYS} days"));
            }
        }
        Ok(())
    }
}

/// Read the file configuration pinned by a runtime transaction, when present.
pub async fn load<C: crate::config::ConfigConnection>(
    db: &C,
) -> Result<UsageRetentionConfig, DbErr> {
    Ok(db.config_read().await.usage_retention)
}

pub async fn save(db: &DatabaseConnection, config: UsageRetentionConfig) -> Result<(), DbErr> {
    use crate::config::ConfigConnection;
    db.config_context()
        .update::<_, DbErr, _>(|candidate| {
            candidate.usage_retention = config;
            Ok(Some(()))
        })
        .await?;
    Ok(())
}

// ---- Retention cleanup ----

/// Distinct hour buckets deleted per DELETE batch (bounds lock duration).
const CLEANUP_BATCH_HOURS: u64 = 24;
/// Upper bound on DELETE batches per table per tick, so a large initial backfill
/// drains over several ticks instead of one unbounded pass.
const CLEANUP_MAX_BATCHES_PER_TICK: usize = 500;
/// Cleanup tick cadence.
const CLEANUP_INTERVAL: Duration = Duration::from_secs(3600);
const AGENT_SESSION_BATCH_ROWS: u64 = 1000;

const TURN_USAGE_TABLE: &str = "turn_usage_hourly";

/// Delete rollup rows in `table` older than `cutoff`, in bounded batches. The
/// signal rollups are collect-only telemetry with no billing coupling, so cleanup
/// deletes purely by age. Returns rows deleted.
async fn cleanup_table(
    db: &DatabaseConnection,
    table: &str,
    cutoff: DateTimeUtc,
) -> Result<u64, DbErr> {
    let backend = db.get_database_backend();
    let mut total = 0u64;
    for _ in 0..CLEANUP_MAX_BATCHES_PER_TICK {
        // Delete all rows for the oldest batch of expired hours. The subquery bounds
        // each statement to `CLEANUP_BATCH_HOURS` distinct hours; the outer delete
        // removes every row (all device_codes / model_names) for those hours.
        let sql = format!(
            "DELETE FROM {table} WHERE hour_bucket IN (\
             SELECT DISTINCT hour_bucket FROM {table} WHERE hour_bucket < ? \
             ORDER BY hour_bucket ASC LIMIT {CLEANUP_BATCH_HOURS})"
        );
        let res = db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                sql,
                vec![Value::from(cutoff)],
            ))
            .await?;
        total += res.rows_affected();
        // Rows strictly decrease each pass, so a zero-affected batch means done.
        if res.rows_affected() == 0 {
            break;
        }
    }
    Ok(total)
}

/// Recover lapsed active sessions, then delete settled sessions older than the
/// configured idle window together with their durable execution rows.
pub(crate) async fn cleanup_agent_sessions(
    db: &DatabaseConnection,
    cutoff: DateTimeUtc,
    now: DateTimeUtc,
) -> Result<(u64, u64), DbErr> {
    let txn = crate::db::begin_write(db, crate::entity::agent_issue_reply::Entity).await?;
    desk_agent_data_store::issue_reply::lifecycle::expire_on(
        &txn,
        now.timestamp_millis(),
        AGENT_SESSION_BATCH_ROWS,
    )
    .await
    .map_err(|error| match error {
        desk_agent_data_store::AgentStoreError::Backend(error) => error,
        _ => DbErr::Custom("Issue reply expiry failed".into()),
    })?;
    txn.commit().await?;
    let store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    crate::agent_session_store::retire_unsupported_sessions(
        db,
        cutoff,
        CLEANUP_MAX_BATCHES_PER_TICK,
        AGENT_SESSION_BATCH_ROWS,
    )
    .await?;
    let mut settle_after = 0;
    let mut settled = 0;
    for _ in 0..CLEANUP_MAX_BATCHES_PER_TICK {
        let rows = agent_session::Entity::find()
            .filter(agent_session::Column::LeaseDeadline.lt(now))
            .filter(
                agent_session::Column::ConversationSchemaVersion.eq(i32::from(
                    desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                )),
            )
            .filter(agent_session::Column::Id.gt(settle_after))
            .order_by_asc(agent_session::Column::Id)
            .limit(AGENT_SESSION_BATCH_ROWS)
            .all(db)
            .await?;
        if rows.is_empty() {
            break;
        }

        for row in &rows {
            settle_after = row.id;
            if store
                .settle_lapsed_session(row, now)
                .await
                .map_err(|error| DbErr::Custom(error.message))?
            {
                settled += 1;
            }
        }
        if rows.len() < AGENT_SESSION_BATCH_ROWS as usize {
            break;
        }
    }

    crate::agent_subagent_store::redact_deleted_content(db, cutoff.timestamp_millis()).await?;
    crate::agent_subagent_store::purge_groups(db, cutoff.timestamp_millis()).await?;
    crate::agent_subagent_store::purge_authority(db, cutoff.timestamp_millis()).await?;
    purge_sessionless_records(db, cutoff).await?;
    desk_agent_data_store::decision_resume::purge_terminal_before_on(
        db,
        cutoff.timestamp_millis(),
        500,
        CLEANUP_MAX_BATCHES_PER_TICK,
    )
    .await?;
    // A scan position cannot grant deletion; every row is rechecked in the write transaction.
    let mut delete_after = 0;
    let mut deleted = 0;
    for _ in 0..CLEANUP_MAX_BATCHES_PER_TICK {
        // Exclude live leases and protected conversations before LIMIT, so a
        // batch made entirely of sessions that must be kept cannot starve
        // every later expired session.
        let rows = agent_session::Entity::find()
            .filter(crate::agent_subagent_store::reclaim_condition(
                cutoff.timestamp_millis(),
            ))
            .filter(agent_session::Column::ConversationId.not_in_subquery(
                desk_agent_data_store::device_roster::configured_conversation_ids(),
            ))
            .filter(
                agent_session::Column::ConversationId.not_in_subquery(
                    desk_agent_data_store::main_request::pending_conversation_ids(),
                ),
            )
            .filter(agent_session::Column::UpdatedAt.lt(cutoff))
            .filter(agent_session::Column::Id.gt(delete_after))
            .filter(
                sea_orm::Condition::any()
                    .add(agent_session::Column::LeaseDeadline.is_null())
                    .add(agent_session::Column::LeaseDeadline.lt(now)),
            )
            .filter(
                agent_session::Column::ConversationId.not_in_subquery(
                    agent_action_item::Entity::find()
                        .select_only()
                        .column(agent_action_item::Column::ConversationId)
                        .filter(agent_action_item::Column::Status.is_in(UNRESOLVED_ACTION_STATES))
                        .into_query(),
                ),
            )
            .filter(
                agent_session::Column::ConversationId.not_in_subquery(
                    agent_exec_task::Entity::find()
                        .select_only()
                        .column(agent_exec_task::Column::ConversationId)
                        .filter(agent_exec_task::Column::Status.is_in(UNRESOLVED_EXEC_STATES))
                        .into_query(),
                ),
            )
            .filter(
                agent_session::Column::ConversationId.not_in_subquery(
                    agent_goal_run::Entity::find()
                        .select_only()
                        .column(agent_goal_run::Column::ConversationId)
                        .filter(
                            agent_goal_run::Column::Status.is_not_in(TERMINAL_GOAL_STATUS_CODES),
                        )
                        .into_query(),
                ),
            )
            .filter(
                // An in-flight conversation timer run keeps its session only
                // until it settles; leaving it out here keeps such sessions from
                // filling a batch that the deletion transaction would skip.
                agent_session::Column::ConversationId.not_in_subquery(
                    agent_schedule::Entity::find()
                        .select_only()
                        .column(agent_schedule::Column::SourceConversationId)
                        .filter(agent_schedule::Column::Kind.eq("conversation_resume"))
                        .filter(agent_schedule::Column::SourceConversationId.is_not_null())
                        .filter(agent_schedule::Column::ActiveRunId.is_not_null())
                        .into_query(),
                ),
            )
            .order_by_asc(agent_session::Column::Id)
            .limit(AGENT_SESSION_BATCH_ROWS)
            .all(db)
            .await?;
        delete_after = rows.last().map_or(0, |row| row.id);
        let ids: Vec<i64> = rows
            .iter()
            .filter(|row| reclaimable_snapshot(row))
            .map(|row| row.id)
            .collect();
        deleted += delete_expired_session_candidates(db, &ids, cutoff).await?;
        if rows.len() < AGENT_SESSION_BATCH_ROWS as usize {
            break;
        }
    }
    Ok((settled, deleted))
}

fn reclaimable_snapshot(row: &agent_session::Model) -> bool {
    if row.conversation_schema_version
        == Some(i32::from(
            desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
        ))
    {
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
            .is_ok_and(|session| !session.turn_state.is_active())
    } else {
        desk_diagnose_core::session::management::SessionManagementMetadata::decode(&row.state_json)
            .is_ok_and(|metadata| {
                metadata.matches_subject(&row.conversation_id, &row.actor_id, &row.device_id)
                    && metadata.surface == desk_diagnose_core::session::AgentSessionSurface::AiAgent
            })
    }
}

/// Rows of a conversation the owner deleted are kept only as a bounded trail
/// for late results. Once the conversation is gone and they are older than the
/// retention window they are removed, so nothing accumulates without a session.
async fn purge_sessionless_records(
    db: &DatabaseConnection,
    cutoff: DateTimeUtc,
) -> Result<(), DbErr> {
    let cutoff_ms = cutoff.timestamp_millis();
    let live = || {
        agent_session::Entity::find()
            .select_only()
            .column(agent_session::Column::ConversationId)
            .into_query()
    };
    let txn = crate::db::begin_write(db, crate::entity::agent_session::Entity).await?;
    let stale_work = agent_action_item::Entity::find()
        .select_only()
        .column(agent_action_item::Column::Id)
        .filter(agent_action_item::Column::UpdatedAt.lt(cutoff))
        .filter(agent_action_item::Column::Status.is_not_in(UNRESOLVED_ACTION_STATES))
        .filter(agent_action_item::Column::ConversationId.not_in_subquery(live()))
        .into_query();
    agent_capability_dispatch_outbox::Entity::delete_many()
        .filter(agent_capability_dispatch_outbox::Column::WorkId.in_subquery(stale_work))
        .exec(&txn)
        .await?;
    agent_action_item::Entity::delete_many()
        .filter(agent_action_item::Column::UpdatedAt.lt(cutoff))
        .filter(agent_action_item::Column::Status.is_not_in(UNRESOLVED_ACTION_STATES))
        .filter(agent_action_item::Column::ConversationId.not_in_subquery(live()))
        .exec(&txn)
        .await?;
    agent_exec_task::Entity::delete_many()
        .filter(agent_exec_task::Column::UpdatedAt.lt(cutoff))
        .filter(agent_exec_task::Column::Status.is_not_in(UNRESOLVED_EXEC_STATES))
        .filter(agent_exec_task::Column::ConversationId.not_in_subquery(live()))
        .exec(&txn)
        .await?;
    agent_goal_run::Entity::delete_many()
        .filter(
            agent_goal_run::Column::GoalId
                .not_in_subquery(crate::agent_subagent_store::pinned_goal_ids()),
        )
        .filter(agent_goal_run::Column::Status.is_in(TERMINAL_GOAL_STATUS_CODES))
        .filter(agent_goal_run::Column::UpdatedAt.lt(cutoff_ms))
        .filter(agent_goal_run::Column::ConversationId.not_in_subquery(live()))
        .exec(&txn)
        .await?;
    agent_goal_open_request::Entity::delete_many()
        .filter(
            agent_goal_open_request::Column::ConversationId
                .not_in_subquery(crate::agent_subagent_store::pinned_conversation_ids()),
        )
        .filter(agent_goal_open_request::Column::CreatedAt.lt(cutoff_ms))
        .filter(agent_goal_open_request::Column::ConversationId.not_in_subquery(live()))
        .exec(&txn)
        .await?;
    agent_approval_delegation::Entity::delete_many()
        .filter(
            agent_approval_delegation::Column::DelegationId
                .not_in_subquery(crate::agent_approval_usage::pinned_delegation_ids()),
        )
        .filter(
            agent_approval_delegation::Column::ConversationId
                .not_in_subquery(crate::agent_subagent_store::pinned_conversation_ids()),
        )
        .filter(agent_approval_delegation::Column::UpdatedAt.lt(cutoff_ms))
        .filter(agent_approval_delegation::Column::ConversationId.not_in_subquery(live()))
        .exec(&txn)
        .await?;
    txn.commit().await
}

/// Recheck idle expiry in the same SQLite transaction that deletes all run data.
/// A concurrent turn update cannot be overwritten by upgrading a stale snapshot:
/// SQLite rejects that write, and the entire batch is rolled back.
async fn delete_expired_session_candidates(
    db: &DatabaseConnection,
    ids: &[i64],
    cutoff: DateTimeUtc,
) -> Result<u64, DbErr> {
    if ids.is_empty() {
        return Ok(0);
    }
    let txn = crate::db::begin_write(db, crate::entity::agent_session::Entity).await?;
    let mut permission_ends = Vec::new();
    let result = async {
        let rows =
            agent_session::Entity::find()
                .filter(agent_session::Column::Id.is_in(ids.iter().copied()))
                .filter(agent_session::Column::ConversationId.not_in_subquery(
                    desk_agent_data_store::device_roster::configured_conversation_ids(),
                ))
                .filter(agent_session::Column::ConversationId.not_in_subquery(
                    desk_agent_data_store::main_request::pending_conversation_ids(),
                ))
                .filter(crate::agent_subagent_store::reclaim_condition(
                    cutoff.timestamp_millis(),
                ))
                .filter(agent_session::Column::UpdatedAt.lt(cutoff))
                .all(&txn)
                .await?;
        let rows: Vec<_> = rows
            .into_iter()
            .filter(reclaimable_snapshot)
            .filter(|row| {
                row.lease_deadline
                    .is_none_or(|deadline| deadline < desk_agent_data_store::datetime::utc_now())
            })
            .collect();
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            let unresolved = agent_action_item::Entity::find()
                .filter(agent_action_item::Column::ConversationId.eq(&row.conversation_id))
                .filter(agent_action_item::Column::Status.is_in(UNRESOLVED_ACTION_STATES))
                .one(&txn)
                .await?
                .is_some()
                || agent_exec_task::Entity::find()
                    .filter(agent_exec_task::Column::ConversationId.eq(&row.conversation_id))
                    .filter(agent_exec_task::Column::Status.is_in(UNRESOLVED_EXEC_STATES))
                    .one(&txn)
                    .await?
                    .is_some();
            let goal_status_codes: Vec<String> = agent_goal_run::Entity::find()
                .select_only()
                .column(agent_goal_run::Column::Status)
                .filter(agent_goal_run::Column::ConversationId.eq(&row.conversation_id))
                .into_tuple()
                .all(&txn)
                .await?;
            let in_flight_timer = agent_schedule::Entity::find()
                .filter(agent_schedule::Column::SourceConversationId.eq(&row.conversation_id))
                .filter(agent_schedule::Column::Kind.eq("conversation_resume"))
                .filter(agent_schedule::Column::ActiveRunId.is_not_null())
                .one(&txn)
                .await?
                .is_some();
            if session_reclaim_blockers(unresolved, goal_status_codes.iter().map(String::as_str))
                .is_empty()
                && !in_flight_timer
            {
                kept.push(row);
            }
        }
        let rows = kept;
        if rows.is_empty() {
            return Ok(0);
        }
        for row in &rows {
            if row.conversation_schema_version
                != Some(i32::from(
                    desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
                ))
            {
                let metadata =
                    desk_diagnose_core::session::management::SessionManagementMetadata::decode(
                        &row.state_json,
                    )
                    .map_err(|_| DbErr::Custom("invalid conversation metadata".into()))?;
                if metadata.is_main() {
                    permission_ends.push(
                        crate::agent_subagent_store::close_root_for_subject_on(
                            &txn,
                            &row.conversation_id,
                            &row.actor_id,
                            &row.device_id,
                            jiff::Timestamp::now().as_millisecond(),
                        )
                        .await?,
                    );
                } else {
                    crate::agent_subagent_store::tombstone_on(
                        &txn,
                        &row.conversation_id,
                        &row.actor_id,
                        &row.device_id,
                        jiff::Timestamp::now().as_millisecond(),
                    )
                    .await?;
                }
                continue;
            }
            let session =
                desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                    .map_err(|error| {
                        DbErr::Custom(format!("invalid current conversation snapshot: {error}"))
                    })?;
            if session.agent_role.is_main() {
                permission_ends.push(
                    crate::agent_subagent_store::close_root_on(
                        &txn,
                        &session,
                        jiff::Timestamp::now().as_millisecond(),
                    )
                    .await?,
                );
            } else {
                crate::agent_subagent_store::tombstone_on(
                    &txn,
                    &row.conversation_id,
                    &session.actor_id,
                    &session.device_id,
                    jiff::Timestamp::now().as_millisecond(),
                )
                .await?;
                let mut ends =
                    desk_diagnose_core::model_observability::permission::PendingEnds::waiting(
                        &session,
                        desk_diagnose_core::model_observability::PermissionOutcome::Cancelled,
                    );
                ends.extend_wait_ends(
                    desk_diagnose_core::model_observability::permission::PendingWaitEnds::collect_for_physical_delete(
                        &session,
                    ),
                );
                permission_ends.push(ends);
            }
        }
        let run_ids: Vec<_> = rows.iter().map(|row| row.conversation_id.clone()).collect();
        // An approved continuation of a reclaimed conversation can no longer
        // run; end it with its source instead of letting it fail when it fires.
        agent_schedule::Entity::update_many()
            .col_expr(
                agent_schedule::Column::Status,
                sea_orm::sea_query::Expr::value("expired"),
            )
            .col_expr(
                agent_schedule::Column::Revision,
                sea_orm::ExprTrait::add(
                    sea_orm::sea_query::Expr::col(agent_schedule::Column::Revision),
                    1,
                ),
            )
            .col_expr(
                agent_schedule::Column::NextRunAt,
                sea_orm::sea_query::Expr::value(Option::<i64>::None),
            )
            .col_expr(
                agent_schedule::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(jiff::Timestamp::now().as_millisecond()),
            )
            .filter(agent_schedule::Column::SourceConversationId.is_in(run_ids.clone()))
            .filter(agent_schedule::Column::Kind.eq("conversation_resume"))
            .filter(agent_schedule::Column::Status.is_in(LIVE_TIMER_STATES))
            .exec(&txn)
            .await?;
        let mut history = Vec::new();
        for row in &rows {
            if row.device_id.is_empty() {
                desk_agent_data_store::device_roster::delete(
                    &txn,
                    &row.actor_id,
                    &row.conversation_id,
                )
                .await?;
            }
            if let Some(scope) = crate::agent_data_store::native_scope_on(
                &txn,
                &row.actor_id,
                &row.device_id,
                &row.conversation_id,
            )
            .await?
            {
                match desk_diagnose_core::future::boxed(|| scope.prepare_reclaim_on(&txn)).await {
                    Ok(Some(observation)) => history.push(observation),
                    Ok(None) => {}
                    Err(error) => log::warn!("expired native status not retained: {error:?}"),
                }
            }
        }
        agent_goal_run::Entity::delete_many()
            .filter(
                agent_goal_run::Column::GoalId
                    .not_in_subquery(crate::agent_subagent_store::pinned_goal_ids()),
            )
            .filter(agent_goal_run::Column::ConversationId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        agent_goal_open_request::Entity::delete_many()
            .filter(
                agent_goal_open_request::Column::ConversationId
                    .not_in_subquery(crate::agent_subagent_store::pinned_conversation_ids()),
            )
            .filter(agent_goal_open_request::Column::ConversationId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        agent_approval_delegation::Entity::delete_many()
            .filter(
                agent_approval_delegation::Column::DelegationId
                    .not_in_subquery(crate::agent_approval_usage::pinned_delegation_ids()),
            )
            .filter(
                agent_approval_delegation::Column::ConversationId
                    .not_in_subquery(crate::agent_subagent_store::pinned_conversation_ids()),
            )
            .filter(agent_approval_delegation::Column::ConversationId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        let work_ids = agent_action_item::Entity::find()
            .select_only()
            .column(agent_action_item::Column::Id)
            .filter(agent_action_item::Column::ConversationId.is_in(run_ids.clone()))
            .into_query();
        agent_capability_dispatch_outbox::Entity::delete_many()
            .filter(agent_capability_dispatch_outbox::Column::WorkId.in_subquery(work_ids))
            .exec(&txn)
            .await?;
        agent_grant_reservation::Entity::delete_many()
            .filter(agent_grant_reservation::Column::RunId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        agent_capability_grant::Entity::delete_many()
            .filter(agent_capability_grant::Column::RunId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        agent_run_event::Entity::delete_many()
            .filter(agent_run_event::Column::RunId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        // Owner secrets go with their conversation, and with queued requests
        // that were never activated.
        let queued: Vec<String> = crate::entity::agent_main_request::Entity::find()
            .select_only()
            .column(crate::entity::agent_main_request::Column::RequestId)
            .filter(
                crate::entity::agent_main_request::Column::ConversationId.is_in(run_ids.clone()),
            )
            .into_tuple()
            .all(&txn)
            .await?;
        desk_agent_data_store::secret_store::delete_for_requests(&txn, &queued).await?;
        desk_agent_data_store::upload_store::delete_for_requests(&txn, &queued).await?;
        desk_agent_data_store::secret_store::delete_for_scope_or_container(
            &txn,
            run_ids.iter().map(String::as_str),
        )
        .await?;
        crate::entity::agent_main_request::Entity::delete_many()
            .filter(
                crate::entity::agent_main_request::Column::ConversationId.is_in(run_ids.clone()),
            )
            .exec(&txn)
            .await?;
        crate::entity::agent_permission_resume::Entity::delete_many()
            .filter(crate::entity::agent_permission_resume::Column::RunId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        agent_action_item::Entity::delete_many()
            .filter(agent_action_item::Column::ConversationId.is_in(run_ids.clone()))
            .exec(&txn)
            .await?;
        use desk_agent_data_store::entity::agent_owner_question;
        agent_owner_question::Entity::delete_many()
            .filter(
                agent_owner_question::Column::ConversationId
                    .is_in(rows.iter().map(|row| row.conversation_id.as_str())),
            )
            .exec(&txn)
            .await?;
        agent_exec_task::Entity::delete_many()
            .filter(agent_exec_task::Column::ConversationId.is_in(run_ids))
            .exec(&txn)
            .await?;
        let expired_conversation_ids: Vec<String> =
            rows.iter().map(|row| row.conversation_id.clone()).collect();
        desk_agent_data_store::history_chunk::delete_for_conversations_on(
            &txn,
            &expired_conversation_ids,
        )
        .await?;
        let deleted = agent_session::Entity::delete_many()
            .filter(agent_session::Column::Id.is_in(rows.iter().map(|row| row.id)))
            .exec(&txn)
            .await?;
        let mut retired = std::collections::BTreeMap::new();
        for row in &rows {
            retired.insert(row.conversation_id.as_str(), row.version);
        }
        for (conversation_id, version) in retired {
            desk_agent_data_store::agent_view_clock::retire_session_on(
                &txn,
                conversation_id,
                version,
            )
            .await?;
        }
        desk_diagnose_core::future::boxed(|| {
            crate::agent_data_store::ReclaimObservation::capture_many_on(&history, &txn)
        })
        .await?;
        Ok(deleted.rows_affected)
    }
    .await;
    match result {
        Ok(deleted) => {
            txn.commit().await?;
            let now_ms = jiff::Timestamp::now().as_millisecond();
            for prepared in permission_ends {
                prepared.submit(now_ms, crate::model_metrics::runtime::submit);
            }
            Ok(deleted)
        }
        Err(error) => {
            txn.rollback().await?;
            Err(error)
        }
    }
}

/// Run one cleanup pass over the TURN rollup table using the current retention config.
/// Returns `(turn_rows, settled_sessions, deleted_sessions)`.
pub async fn cleanup_once(
    db: &DatabaseConnection,
    now: DateTimeUtc,
) -> Result<(u64, u64, u64), DbErr> {
    if let Err(error) = crate::agent_attachment_store::cleanup(db).await {
        log::warn!("Conversation attachment cleanup failed: {error}");
    }
    if let Err(error) = crate::agent_skills::fetch::purge(db, now.timestamp_millis()).await {
        log::warn!("Skill archive cleanup failed: {error:?}");
    }
    if let Err(error) = crate::agent_skills::assets::cleanup_orphan_assets(db).await {
        log::warn!("Skill asset orphan cleanup failed: {error}");
    }
    let cfg = load(db).await?;
    let turn = cleanup_table(
        db,
        TURN_USAGE_TABLE,
        now - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(
            24 * (cfg.turn_days as i64),
        )),
    )
    .await?;
    // Secrets no conversation admitted and no queued request carries expire.
    if let Err(error) =
        desk_agent_data_store::secret_store::purge_unbound_expired(db, now.timestamp_millis()).await
    {
        log::warn!("Unbound owner secret cleanup failed: {error:?}");
    }
    if let Err(error) =
        desk_agent_data_store::upload_store::purge_unbound_expired(db, now.timestamp_millis()).await
    {
        log::warn!("Unbound owner upload cleanup failed: {error:?}");
    }
    let (settled, sessions) = cleanup_agent_sessions(
        db,
        now - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(
            24 * (cfg.agent_session_days as i64),
        )),
        now,
    )
    .await?;
    Ok((turn, settled, sessions))
}

/// Run the retention cleanup forever on a fixed interval. Spawned once after the
/// signal DB is initialized (Default / Signaling / ServiceDaemon modes).
pub async fn run_retention_cleanup_loop(db: DatabaseConnection) {
    let mut cadence = desk_agent_data_store::output_gc::CleanupCadence::new(CLEANUP_INTERVAL);
    loop {
        if cadence.take_retention(std::time::Instant::now()) {
            match cleanup_once(&db, desk_agent_data_store::datetime::utc_now()).await {
                Ok((t, settled, sessions)) if t > 0 || settled > 0 || sessions > 0 => {
                    log::info!(
                        "Signal retention cleanup deleted {t} TURN rollup rows, \
                     settled {settled} lapsed and deleted {sessions} agent sessions"
                    );
                }
                Ok(_) => {}
                Err(e) => log::warn!("Signal usage retention cleanup failed: {e}"),
            }
        }
        match crate::agent_data_store::run_output_gc_once(&db).await {
            Ok(outcome) => {
                if outcome.removed > 0 {
                    log::info!(
                        "Agent provenance cleanup deleted {} output proof(s), releasing {} metadata bytes",
                        outcome.removed,
                        outcome.refunded_metadata_bytes
                    );
                }
                if outcome.failed_actors > 0 || outcome.invalid > 0 {
                    log::warn!(
                        "Agent provenance cleanup deferred {} account(s) and retained {} invalid proof(s)",
                        outcome.failed_actors,
                        outcome.invalid
                    );
                }
            }
            Err(_) => {
                log::warn!("Agent provenance cleanup could not finish; the durable scan will retry")
            }
        }
        let gc_interval = Duration::from_millis(
            crate::agent_data_config::policy(&db)
                .await
                .limits
                .processing
                .output_gc_interval_ms,
        );
        tokio::time::sleep(cadence.next_delay(std::time::Instant::now(), gc_interval)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Schema};

    async fn memory_db() -> DatabaseConnection {
        crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn load_default_when_absent() {
        let db = memory_db().await;
        let cfg = load(&db).await.unwrap();
        assert_eq!(cfg, UsageRetentionConfig::default());
        assert_eq!(cfg.turn_days, DEFAULT_RETENTION_DAYS);
    }

    #[tokio::test]
    async fn save_then_load_round_trips() {
        let db = memory_db().await;
        save(
            &db,
            UsageRetentionConfig {
                turn_days: 90,
                agent_session_days: 60,
            },
        )
        .await
        .unwrap();
        let loaded = load(&db).await.unwrap();
        assert_eq!(loaded.turn_days, 90);
        assert_eq!(loaded.agent_session_days, 60);
    }

    #[tokio::test]
    async fn save_is_last_write_wins_on_singleton_row() {
        let db = memory_db().await;
        save(
            &db,
            UsageRetentionConfig {
                turn_days: 30,
                agent_session_days: 30,
            },
        )
        .await
        .unwrap();
        save(
            &db,
            UsageRetentionConfig {
                turn_days: 7,
                agent_session_days: 14,
            },
        )
        .await
        .unwrap();
        let saved = load(&db).await.unwrap();
        assert_eq!(saved.turn_days, 7);
        assert_eq!(saved.agent_session_days, 14);
    }

    #[test]
    fn validate_rejects_out_of_range() {
        assert!(
            UsageRetentionConfig {
                turn_days: 0,
                agent_session_days: 30,
            }
            .validate()
            .is_err()
        );
        assert!(
            UsageRetentionConfig {
                turn_days: MAX_RETENTION_DAYS + 1,
                agent_session_days: 30,
            }
            .validate()
            .is_err()
        );
        assert!(
            UsageRetentionConfig {
                turn_days: 1,
                agent_session_days: 30,
            }
            .validate()
            .is_ok()
        );
    }

    // ---- cleanup ----

    use crate::entity::turn_usage;
    use sea_orm::ActiveModelTrait;

    async fn cleanup_db() -> DatabaseConnection {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let schema = Schema::new(db.get_database_backend());
        for stmt in [
            schema.entity_table(turn_usage::Entity),
            schema.entity_table(agent_session::Entity),
            schema.entity_table(crate::entity::agent_session_history_chunk::Entity),
            schema.entity_table(agent_exec_task::Entity),
            schema.entity_table(agent_action_item::Entity),
            schema.entity_table(agent_capability_dispatch_outbox::Entity),
            schema.entity_table(agent_capability_grant::Entity),
            schema.entity_table(agent_grant_reservation::Entity),
            schema.entity_table(agent_run_event::Entity),
            schema.entity_table(crate::entity::agent_permission_resume::Entity),
            schema.entity_table(desk_agent_data_store::entity::agent_decision_resume::Entity),
        ] {
            db.execute(&stmt).await.unwrap();
        }
        crate::db::ensure_lifecycle_tables(&db).await;
        db
    }

    fn now() -> DateTimeUtc {
        sea_orm::prelude::Date::from_ymd_opt(2026, 7, 8)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
    }

    fn days_ago(d: i64) -> DateTimeUtc {
        now()
            - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_hours(
                24 * d,
            ))
    }

    async fn seed_turn(db: &DatabaseConnection, device: &str, hour: DateTimeUtc) {
        turn_usage::ActiveModel {
            device_code: Set(device.into()),
            hour_bucket: Set(hour),
            relay_received_bytes: Set(10),
            relay_sent_bytes: Set(20),
            relay_received_pkts: Set(1),
            relay_sent_pkts: Set(2),
            control_received_bytes: Set(3),
            control_sent_bytes: Set(4),
            control_received_pkts: Set(1),
            control_sent_pkts: Set(1),
            updated_at: Set(hour),
        }
        .insert(db)
        .await
        .unwrap();
    }

    async fn turn_hours(db: &DatabaseConnection) -> Vec<DateTimeUtc> {
        let mut hs: Vec<DateTimeUtc> = turn_usage::Entity::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.hour_bucket)
            .collect();
        hs.sort();
        hs
    }

    async fn seed_session(
        db: &DatabaseConnection,
        conversation_id: &str,
        updated_at: DateTimeUtc,
        active: bool,
        lease_deadline: Option<DateTimeUtc>,
    ) {
        use desk_agent_protocol::AgentScope;
        use desk_diagnose_core::session::PersistedAgentSession;

        let mut session = PersistedAgentSession::new(
            conversation_id,
            "1",
            "device-1",
            0,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            updated_at.to_rfc3339(),
        );
        if matches!(conversation_id, "timer-source" | "timer-running") {
            session.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
            session.input_revision = 1;
            session.begin_focus_epoch(1, Vec::new()).unwrap();
            session.bind_agent_input_targets(&[]).unwrap();
        }
        if active {
            session
                .begin_turn(
                    "turn-1",
                    Some("request-1".into()),
                    Some("browser-1".into()),
                    0,
                    session.scope_snapshot.clone(),
                    updated_at.to_rfc3339(),
                )
                .unwrap();
        }
        agent_session::ActiveModel {
            conversation_id: Set(conversation_id.into()),
            actor_id: Set("1".into()),
            device_id: Set("device-1".into()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            state_json: Set(serde_json::to_string(&session).unwrap()),
            version: Set(0),
            lease_token: Set(session.lease_token as i64),
            lease_deadline: Set(lease_deadline),
            created_at: Set(updated_at),
            updated_at: Set(updated_at),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cleanup_deletes_only_expired() {
        let db = cleanup_db().await;
        seed_turn(&db, "d1", days_ago(0)).await;
        seed_turn(&db, "d1", days_ago(40)).await;
        seed_turn(&db, "d1", days_ago(200)).await;
        // 30d retention.
        let deleted = cleanup_table(&db, TURN_USAGE_TABLE, days_ago(30))
            .await
            .unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(turn_hours(&db).await, vec![days_ago(0)]);
    }

    #[tokio::test]
    async fn cleanup_is_idempotent() {
        let db = cleanup_db().await;
        seed_turn(&db, "d1", days_ago(200)).await;
        assert_eq!(
            cleanup_table(&db, TURN_USAGE_TABLE, days_ago(30))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            cleanup_table(&db, TURN_USAGE_TABLE, days_ago(30))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn cleanup_batches_more_than_one_pass() {
        let db = cleanup_db().await;
        for d in 40..40 + (CLEANUP_BATCH_HOURS as i64) + 5 {
            seed_turn(&db, "d1", days_ago(d)).await;
        }
        let deleted = cleanup_table(&db, TURN_USAGE_TABLE, days_ago(30))
            .await
            .unwrap();
        assert_eq!(deleted, CLEANUP_BATCH_HOURS + 5);
        assert!(turn_hours(&db).await.is_empty());
    }

    #[tokio::test]
    async fn agent_session_cleanup_deletes_only_old_settled_rows_and_recovers_lapsed() {
        let db = cleanup_db().await;
        seed_session(&db, "recent", days_ago(5), false, None).await;
        seed_session(&db, "old-settled", days_ago(40), false, None).await;
        seed_session(&db, "coordinator", days_ago(40), false, None).await;
        seed_session(&db, "old-with-queue", days_ago(40), false, None).await;
        desk_agent_data_store::device_roster::replace(&db, "1", "coordinator", 0, vec![])
            .await
            .unwrap();
        for (conversation, state) in [("old-with-queue", "queued"), ("old-settled", "cancelled")] {
            crate::entity::agent_main_request::ActiveModel {
                request_id: Set(format!("request-{conversation}")),
                conversation_id: Set(conversation.into()),
                actor_id: Set("1".into()),
                client_message_id: Set("message".into()),
                submission_sha256: Set("0".repeat(64)),
                state: Set(state.into()),
                coordinated: Set(false),
                coordination_attempts: Set(0),
                pending_input_json: Set(None),
                input_revision: Set(None),
                accepted_at_ms: Set(days_ago(40).timestamp_millis()),
                updated_at_ms: Set(days_ago(40).timestamp_millis()),
                ..Default::default()
            }
            .insert(&db)
            .await
            .unwrap();
        }
        seed_session(
            &db,
            "old-live",
            days_ago(40),
            true,
            Some(
                now()
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_hours(1),
                    ),
            ),
        )
        .await;
        seed_session(
            &db,
            "old-lapsed",
            days_ago(40),
            true,
            Some(
                now()
                    - desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_hours(1),
                    ),
            ),
        )
        .await;

        let (settled, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(settled, 1);
        assert_eq!(deleted, 1);
        let rows = agent_session::Entity::find().all(&db).await.unwrap();
        let ids: Vec<_> = rows
            .iter()
            .map(|row| row.conversation_id.as_str())
            .collect();
        assert_eq!(ids.len(), 5);
        assert!(ids.contains(&"coordinator"));
        assert!(ids.contains(&"old-with-queue"));
        let requests = crate::entity::agent_main_request::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].conversation_id, "old-with-queue");
        assert!(ids.contains(&"recent"));
        assert!(ids.contains(&"old-live"));
        assert!(ids.contains(&"old-lapsed"));
        let recovered = rows
            .iter()
            .find(|row| row.conversation_id == "old-lapsed")
            .unwrap();
        let recovered: desk_diagnose_core::session::PersistedAgentSession =
            serde_json::from_str(&recovered.state_json).unwrap();
        assert!(!recovered.turn_state.is_active());
    }

    fn goal_for(conversation_id: &str, now_ms: u64) -> desk_diagnose_core::goal::GoalRun {
        desk_diagnose_core::goal::GoalRun::new(
            format!("goal-{conversation_id}"),
            conversation_id.into(),
            "1".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "Finish the report".into(),
            "message-1".into(),
            desk_diagnose_core::goal::GoalOpening::OwnerRequest,
            desk_diagnose_core::goal::GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            now_ms,
            desk_diagnose_core::goal::GoalLimits::default(),
        )
        .unwrap()
    }

    async fn insert_goal(db: &DatabaseConnection, goal: &desk_diagnose_core::goal::GoalRun) {
        let txn = crate::db::begin_write(db, agent_session::Entity)
            .await
            .unwrap();
        crate::agent_goal_store::insert_on(&txn, goal)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }

    #[tokio::test]
    async fn reclaim_keeps_live_goals_and_unresolved_work_and_expires_timers() {
        use desk_agent_protocol::schedule::{ScheduleRule, ScheduledTaskKind};
        use sea_orm::ActiveModelTrait;
        let db = cleanup_db().await;
        let old = days_ago(40);
        let old_ms = old.timestamp_millis() as u64;
        for id in ["goal-held", "work-held", "timer-source"] {
            seed_session(&db, id, old, false, None).await;
        }
        insert_goal(&db, &goal_for("goal-held", old_ms)).await;
        let mut finished = goal_for("timer-source", old_ms);
        finished
            .cancel_for_removal(
                desk_diagnose_core::goal::GoalRemovalReason::OwnerDisabled,
                old_ms,
            )
            .unwrap();
        insert_goal(&db, &finished).await;
        agent_exec_task::ActiveModel {
            exec_request_id: Set("exec-unknown".into()),
            execution_generation: Set("generation".into()),
            conversation_id: Set("work-held".into()),
            tool_call_id: Set("call-1".into()),
            target_connection_id: Set("host".into()),
            target_device_id: Set("device-1".into()),
            status: Set(crate::agent_exec_store::STATUS_UNKNOWN.into()),
            disposition_json: Set(None),
            result_text: Set(None),
            event_id: Set("event-1".into()),
            delivery_state: Set("pending".into()),
            deadline: Set(Some(old)),
            created_at: Set(old),
            updated_at: Set(old),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let store = crate::schedule_store::ScheduleStore::new(db.clone());
        let mut draft = crate::schedule_store::tests::draft();
        draft.kind = ScheduledTaskKind::ConversationResume;
        draft.source_conversation_id = Some("timer-source".into());
        draft.requirement_revision = Some(1);
        draft.spec.rule = ScheduleRule::Once {
            at: (now()
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_hours(24),
                ))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        };
        let timer = store
            .create_pending_task(1, &draft, now().timestamp_millis())
            .await
            .unwrap();
        assert_eq!(timer.status, "pending_review");

        let (_, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        let remaining: Vec<_> = agent_session::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.conversation_id)
            .collect();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&"goal-held".to_string()));
        assert!(remaining.contains(&"work-held".to_string()));
        let timer = store.read(1, &timer.schedule_id).await.unwrap();
        assert_eq!(timer.status, "expired");
        assert_eq!(timer.next_run_at, None);
        assert!(
            agent_goal_run::Entity::find()
                .filter(agent_goal_run::Column::ConversationId.eq("timer-source"))
                .one(&db)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn reclaim_reads_goal_status_codes_and_skips_in_flight_timers() {
        use desk_agent_protocol::schedule::{ScheduleRule, ScheduledTaskKind};
        use sea_orm::ActiveModelTrait;
        let db = cleanup_db().await;
        let old = days_ago(40);
        let old_ms = old.timestamp_millis() as u64;
        for id in ["corrupt-finished", "unknown-status", "timer-running"] {
            seed_session(&db, id, old, false, None).await;
        }
        // A finished goal whose stored state no longer decodes must not stop
        // the sweep; its status column already says it ended.
        let mut finished = goal_for("corrupt-finished", old_ms);
        finished
            .cancel_for_removal(
                desk_diagnose_core::goal::GoalRemovalReason::OwnerDisabled,
                old_ms,
            )
            .unwrap();
        insert_goal(&db, &finished).await;
        // A status this build does not recognize keeps its session.
        insert_goal(&db, &goal_for("unknown-status", old_ms)).await;
        for (conversation, status, state_json) in [
            ("corrupt-finished", None, Some("{not json")),
            ("unknown-status", Some("some_future_state"), None),
        ] {
            let row = agent_goal_run::Entity::find()
                .filter(agent_goal_run::Column::ConversationId.eq(conversation))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let mut row: agent_goal_run::ActiveModel = row.into();
            if let Some(status) = status {
                row.status = Set(status.into());
            }
            if let Some(state_json) = state_json {
                row.state_json = Set(state_json.into());
            }
            row.update(&db).await.unwrap();
        }
        let store = crate::schedule_store::ScheduleStore::new(db.clone());
        let mut draft = crate::schedule_store::tests::draft();
        draft.kind = ScheduledTaskKind::ConversationResume;
        draft.source_conversation_id = Some("timer-running".into());
        draft.requirement_revision = Some(1);
        draft.spec.rule = ScheduleRule::Once {
            at: (now()
                + desk_agent_data_store::datetime::database_interval(
                    jiff::SignedDuration::from_hours(24),
                ))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        };
        let timer = store
            .create_pending_task(1, &draft, now().timestamp_millis())
            .await
            .unwrap();
        let row = agent_schedule::Entity::find()
            .filter(agent_schedule::Column::ScheduleId.eq(&timer.schedule_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut row: agent_schedule::ActiveModel = row.into();
        row.active_run_id = Set(Some("run-in-flight".into()));
        row.update(&db).await.unwrap();

        let (_, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        let mut remaining: Vec<_> = agent_session::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.conversation_id)
            .collect();
        remaining.sort();
        assert_eq!(remaining, ["timer-running", "unknown-status"]);
    }

    #[tokio::test]
    async fn expired_conversations_take_their_secrets_and_unbound_ones_expire() {
        use desk_agent_data_store::secret_store::{self, SecretBinding, SecretOrigin};
        let db = cleanup_db().await;
        seed_session(&db, "recent", days_ago(5), false, None).await;
        seed_session(&db, "old-settled", days_ago(40), false, None).await;
        crate::entity::agent_main_request::ActiveModel {
            request_id: Set("request-old".into()),
            conversation_id: Set("old-settled".into()),
            actor_id: Set("1".into()),
            client_message_id: Set("message".into()),
            submission_sha256: Set("0".repeat(64)),
            state: Set("cancelled".into()),
            coordinated: Set(false),
            coordination_attempts: Set(0),
            pending_input_json: Set(None),
            input_revision: Set(None),
            accepted_at_ms: Set(days_ago(40).timestamp_millis()),
            updated_at_ms: Set(days_ago(40).timestamp_millis()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let key = crate::agent_secrets::key(&db).await.unwrap();
        let mut refs = Vec::new();
        for (origin, created) in [
            ("recent", now().timestamp_millis()),
            ("old", days_ago(40).timestamp_millis()),
            ("queued", days_ago(1).timestamp_millis()),
            ("orphan", days_ago(2).timestamp_millis()),
        ] {
            refs.push(
                secret_store::prepare_owner_input(
                    &db,
                    &key,
                    "1",
                    &SecretOrigin::Ask {
                        owner_request_id: origin,
                    },
                    &["<secret:in1>"],
                    &[format!("{origin}-value")],
                    &desk_diagnose_core::redaction::CustomRules::none(),
                    |_| true,
                    created,
                )
                .await
                .unwrap()
                .entered_refs,
            );
        }
        for (entered, scope) in [(&refs[0], "recent"), (&refs[1], "old-settled")] {
            secret_store::bind_entered(
                &db,
                "1",
                entered,
                &SecretBinding {
                    scope_id: scope,
                    container_id: scope,
                    source_conversation_id: scope,
                    source_message_id: "message",
                },
                1,
            )
            .await
            .unwrap();
        }
        secret_store::link_request(&db, "1", &refs[2], "request-old")
            .await
            .unwrap();
        cleanup_once(&db, now()).await.unwrap();
        let left: Vec<_> = desk_agent_data_store::entity::agent_secret::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.secret_ref)
            .collect();
        assert_eq!(left, refs[0]);
    }

    #[tokio::test]
    async fn cleanup_once_uses_config_windows() {
        let db = cleanup_db().await;
        // Default config = 30d for both.
        seed_turn(&db, "d1", days_ago(0)).await;
        seed_turn(&db, "d1", days_ago(400)).await;
        let (turn, settled, sessions) = cleanup_once(&db, now()).await.unwrap();
        assert_eq!(turn, 1);
        assert_eq!(settled, 0);
        assert_eq!(sessions, 0);
        assert_eq!(turn_hours(&db).await, vec![days_ago(0)]);
    }

    #[tokio::test]
    async fn stale_cleanup_candidates_cannot_delete_resumed_or_refreshed_sessions() {
        let db = cleanup_db().await;
        for run in ["resumed", "refreshed", "expired"] {
            seed_session(&db, run, days_ago(40), false, None).await;
        }
        let candidates = agent_session::Entity::find().all(&db).await.unwrap();
        for row in &candidates {
            let mut updated: agent_session::ActiveModel = row.clone().into();
            match row.conversation_id.as_str() {
                "resumed" => {
                    let mut session =
                        desk_diagnose_core::session::PersistedAgentSession::decode_json(
                            &row.state_json,
                        )
                        .unwrap();
                    session
                        .begin_turn(
                            "new-turn",
                            None,
                            None,
                            0,
                            session.scope_snapshot.clone(),
                            now().to_rfc3339(),
                        )
                        .unwrap();
                    updated.state_json = Set(session.encode_json_for_storage().unwrap());
                    updated.lease_token = Set(session.lease_token as i64);
                    updated.lease_deadline = Set(Some(
                        now()
                            + desk_agent_data_store::datetime::database_interval(
                                jiff::SignedDuration::from_hours(1),
                            ),
                    ));
                }
                "refreshed" => updated.updated_at = Set(now()),
                _ => continue,
            }
            updated.update(&db).await.unwrap();
        }
        let ids: Vec<_> = candidates.iter().map(|row| row.id).collect();
        assert_eq!(
            delete_expired_session_candidates(&db, &ids, days_ago(30))
                .await
                .unwrap(),
            1
        );
        let remaining = agent_session::Entity::find().all(&db).await.unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|row| row.conversation_id != "expired"));
    }
    #[tokio::test]
    async fn unreadable_expiry_advances_past_a_full_invalid_page() {
        let db = cleanup_db().await;
        for index in 0..AGENT_SESSION_BATCH_ROWS {
            seed_session(&db, &format!("invalid-{index}"), days_ago(40), false, None).await;
        }
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                sea_orm::sea_query::Expr::value("{"),
            )
            .exec(&db)
            .await
            .unwrap();
        seed_session(&db, "expired-old", days_ago(40), false, None).await;
        let row = agent_session::Entity::find()
            .filter(agent_session::Column::ConversationId.eq("expired-old"))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&row.state_json).unwrap();
        value["surface"] = serde_json::json!("ai_agent");
        value["conversation_schema_version"] =
            serde_json::json!(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION - 1);
        value["agent_data"] = serde_json::json!({"model_history_exclusions": []});
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::ConversationSchemaVersion,
                sea_orm::sea_query::Expr::value(
                    i32::from(desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION) - 1,
                ),
            )
            .col_expr(
                agent_session::Column::StateJson,
                sea_orm::sea_query::Expr::value(value.to_string()),
            )
            .filter(agent_session::Column::Id.eq(row.id))
            .exec(&db)
            .await
            .unwrap();
        let (_, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            agent_session::Entity::find().all(&db).await.unwrap().len(),
            AGENT_SESSION_BATCH_ROWS as usize
        );
    }

    #[tokio::test]
    async fn expired_session_cleanup_deletes_cold_history_chunks() {
        let db = cleanup_db().await;
        seed_session(&db, "expired-cold", days_ago(40), false, None).await;
        desk_agent_data_store::history_chunk::append_chunk_on(
            &db,
            desk_agent_data_store::history_chunk::NewHistoryChunk {
                conversation_id: "expired-cold".into(),
                actor_id: "actor".into(),
                chunk_seq: 0,
                start_index: 0,
                message_count: 32,
                first_message_id: "m0".into(),
                last_message_id: "m31".into(),
                chunk_json: "{}".into(),
                created_at_ms: 1_700_000_000_000,
            },
        )
        .await
        .unwrap();
        let (_, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        assert!(
            desk_agent_data_store::history_chunk::load_all_chunks_on(&db, "expired-cold")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn expired_session_retirement_advances_generation_and_monotonic_seq() {
        let db = cleanup_db().await;
        crate::db::ensure_lifecycle_tables(&db).await;
        seed_session(&db, "retired-conv", days_ago(40), false, None).await;
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::Version,
                sea_orm::sea_query::Expr::value(7_i64),
            )
            .filter(agent_session::Column::ConversationId.eq("retired-conv"))
            .exec(&db)
            .await
            .unwrap();
        desk_agent_data_store::agent_view_clock::bump_on(&db, "retired-conv")
            .await
            .unwrap();
        let before = desk_agent_data_store::agent_view_clock::read_on(&db, "retired-conv")
            .await
            .unwrap();
        let old_seq = desk_agent_data_store::agent_view_clock::compose_seq(7, before.seq).unwrap();

        let (_, deleted) = cleanup_agent_sessions(&db, days_ago(30), now())
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        // Recreate the same conversation_id at version 0 and verify snapshot generation/seq.
        let mut recreated = desk_diagnose_core::session::PersistedAgentSession::new(
            "retired-conv",
            "actor",
            "device-1",
            0,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-01-01T00:00:00Z",
        );
        recreated.surface = desk_diagnose_core::session::AgentSessionSurface::AiAgent;
        agent_session::ActiveModel {
            conversation_id: Set("retired-conv".into()),
            actor_id: Set("actor".into()),
            device_id: Set("device-1".into()),
            state_json: Set(recreated.encode_json_for_storage().unwrap()),
            version: Set(0),
            lease_token: Set(0),
            lease_deadline: Set(None),
            created_at: Set(now()),
            updated_at: Set(now()),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let snapshot_store = crate::agent_session_store::SignalAgentSessionStore::new(db);
        let snap = snapshot_store
            .read_agent_snapshot_for_subject("retired-conv", "actor", "device-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.session.session_generation, 2);
        assert!(snap.session.seq > old_seq);
    }
}
