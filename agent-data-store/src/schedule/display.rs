//! Owner-facing projection of a periodic conversation resume: runs done, what
//! a due run waits for and the remaining calendar.
use super::{ScheduleStoreError, started_runs_on};
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use desk_agent_protocol::schedule::ScheduleSpec;
use desk_agent_protocol::schedule::management::{PeriodicDisplay, PeriodicWaiting};
use desk_diagnose_core::schedule::{due::periodic_next, timezone::upcoming_runs};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

/// Runs started and the calendar projection of a periodic conversation
/// resume; `None` for every other task.
pub async fn periodic_view_on<C: ConnectionTrait>(
    db: &C,
    task: &entity::Model,
    spec: &ScheduleSpec,
    now_ms: i64,
) -> Result<Option<(u32, PeriodicDisplay)>, ScheduleStoreError> {
    if task.kind != "conversation_resume" || spec.until.is_none() {
        return Ok(None);
    }
    let runs_started = started_runs_on(db, &task.schedule_id).await?;
    let active_run = match task.active_run_id.as_deref() {
        Some(run_id) => {
            run::Entity::find()
                .filter(run::Column::RunId.eq(run_id))
                .one(db)
                .await?
        }
        None => None,
    };
    let display = periodic_display(task, spec, active_run.as_ref(), runs_started, now_ms)?;
    let runs_started = u32::try_from(runs_started).map_err(|_| ScheduleStoreError::Invalid)?;
    Ok(Some((runs_started, display)))
}

/// At most one due run waits: either the active run that has not started and
/// can still start before its deadline or, while a run is executing, a slot
/// that came due meanwhile. Upcoming runs start after `now_ms`, end before
/// `until.end_at` and leave room for that waiting run within `max_runs`.
pub fn periodic_display(
    task: &entity::Model,
    spec: &ScheduleSpec,
    active_run: Option<&run::Model>,
    runs_started: u64,
    now_ms: i64,
) -> Result<PeriodicDisplay, ScheduleStoreError> {
    let next = periodic_next(spec, task.next_run_at, runs_started, now_ms);
    let pending =
        active_run.filter(|work| work.started_at.is_none() && now_ms < work.start_deadline);
    let waiting = match pending {
        Some(work) if work.status == "waiting_device" => PeriodicWaiting::Device,
        Some(work)
            if work.status == "queued" && work.scheduled_at.is_some_and(|at| at <= now_ms) =>
        {
            PeriodicWaiting::SessionIdle
        }
        None if active_run.is_some() && next.is_some_and(|at| at <= now_ms) => {
            PeriodicWaiting::SessionIdle
        }
        _ => PeriodicWaiting::None,
    };
    let Some(next) = next else {
        return Ok(PeriodicDisplay {
            waiting,
            upcoming_runs: vec![],
        });
    };
    let mut upcoming = upcoming_runs(spec, now_ms).map_err(|_| ScheduleStoreError::Invalid)?;
    let waiting_run = u64::from(pending.is_some() || next <= now_ms);
    if let Some(max_runs) = spec.until.as_ref().and_then(|until| until.max_runs) {
        let remaining = u64::from(max_runs).saturating_sub(runs_started + waiting_run);
        upcoming.truncate(usize::try_from(remaining).unwrap_or(usize::MAX));
    }
    Ok(PeriodicDisplay {
        waiting,
        upcoming_runs: upcoming,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::test_host::continuation_rows;
    use desk_agent_protocol::schedule::{ScheduleRule, ScheduleUntil};
    use sea_orm::{ActiveModelTrait, Database, IntoActiveModel, Set};

    const MINUTE: i64 = 60_000;

    fn at(value: &str) -> i64 {
        value.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    /// Every ten minutes from 00:00, at most `max_runs`, ending at 01:00.
    fn spec(max_runs: Option<u32>) -> ScheduleSpec {
        ScheduleSpec {
            schema_version: 1,
            rule: ScheduleRule::Interval {
                every_seconds: 600,
                anchor_at: "2026-12-01T00:00:00Z".into(),
            },
            until: Some(ScheduleUntil {
                end_at: Some("2026-12-01T01:00:00Z".into()),
                max_runs,
            }),
        }
    }

    /// The task and its active run `run`, started at 00:00.
    async fn rows() -> (sea_orm::DatabaseConnection, entity::Model, run::Model) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        continuation_rows(&db, "running", None, false, None).await;
        let task = entity::Entity::find().one(&db).await.unwrap().unwrap();
        let work = run::Entity::find().one(&db).await.unwrap().unwrap();
        (db, task, work)
    }

    fn queued(mut work: run::Model, scheduled_at: i64) -> run::Model {
        work.status = "queued".into();
        work.started_at = None;
        work.scheduled_at = Some(scheduled_at);
        work
    }

    fn runs(times: &[&str]) -> Vec<String> {
        times.iter().map(|time| time.to_string()).collect()
    }

    #[tokio::test]
    async fn a_queued_due_run_waits_for_the_idle_session_and_takes_one_remaining_run() {
        let (_db, mut task, work) = rows().await;
        let now = at("2026-12-01T00:25:00Z");
        // The pending run holds the 00:20 slot; the cursor stays in the past.
        task.next_run_at = Some(at("2026-12-01T00:20:00Z"));
        let work = queued(work, at("2026-12-01T00:20:00Z"));
        let display = periodic_display(&task, &spec(Some(4)), Some(&work), 1, now).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::SessionIdle);
        // 4 runs - 1 started - 1 waiting: two after now, none from the past.
        assert_eq!(
            display.upcoming_runs,
            runs(&["2026-12-01T00:30:00Z", "2026-12-01T00:40:00Z"])
        );
        let not_due = queued(work, now + MINUTE);
        let display = periodic_display(&task, &spec(Some(4)), Some(&not_due), 1, now).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::None);
    }

    #[tokio::test]
    async fn a_run_waiting_for_its_offline_device_waits_for_the_device() {
        let (_db, mut task, mut work) = rows().await;
        let now = at("2026-12-01T00:25:00Z");
        task.next_run_at = Some(at("2026-12-01T00:30:00Z"));
        work.status = "waiting_device".into();
        work.started_at = None;
        let display = periodic_display(&task, &spec(None), Some(&work), 0, now).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::Device);
        // Without a run limit the calendar runs to the end time.
        assert_eq!(
            display.upcoming_runs,
            runs(&[
                "2026-12-01T00:30:00Z",
                "2026-12-01T00:40:00Z",
                "2026-12-01T00:50:00Z"
            ])
        );
    }

    #[tokio::test]
    async fn a_slot_due_while_a_run_executes_waits_for_the_idle_session() {
        let (_db, mut task, work) = rows().await;
        let now = at("2026-12-01T00:25:00Z");
        task.next_run_at = Some(at("2026-12-01T00:20:00Z"));
        let display = periodic_display(&task, &spec(Some(4)), Some(&work), 2, now).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::SessionIdle);
        assert_eq!(display.upcoming_runs, runs(&["2026-12-01T00:30:00Z"]));
        // A future next slot while a run executes is not waiting.
        task.next_run_at = Some(at("2026-12-01T00:30:00Z"));
        let display = periodic_display(&task, &spec(Some(4)), Some(&work), 2, now).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::None);
        assert_eq!(
            display.upcoming_runs,
            runs(&["2026-12-01T00:30:00Z", "2026-12-01T00:40:00Z"])
        );
    }

    #[tokio::test]
    async fn no_next_run_after_the_last_run_a_self_cancel_or_the_end() {
        let (_db, mut task, work) = rows().await;
        let now = at("2026-12-01T00:25:00Z");
        task.next_run_at = Some(at("2026-12-01T00:20:00Z"));
        // The last run is still executing: the due slot never runs.
        let last = periodic_display(&task, &spec(Some(3)), Some(&work), 3, now).unwrap();
        assert_eq!(
            last,
            PeriodicDisplay {
                waiting: PeriodicWaiting::None,
                upcoming_runs: vec![]
            }
        );
        // The run ended its own task and has not settled yet.
        let mut cancelled = task.clone();
        cancelled.next_run_at = None;
        let display = periodic_display(&cancelled, &spec(Some(9)), Some(&work), 1, now).unwrap();
        assert!(display.upcoming_runs.is_empty());
        assert_eq!(display.waiting, PeriodicWaiting::None);
        // The calendar ended at the last slot: its pending run still waits.
        let mut pending = queued(work, at("2026-12-01T00:50:00Z"));
        pending.start_deadline = at("2026-12-01T01:00:00Z");
        let display = periodic_display(
            &cancelled,
            &spec(Some(9)),
            Some(&pending),
            1,
            at("2026-12-01T00:55:00Z"),
        )
        .unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::SessionIdle);
        assert!(display.upcoming_runs.is_empty());
        // Past the end time the pending run can no longer start.
        let late = at("2026-12-01T01:05:00Z");
        let display = periodic_display(&task, &spec(Some(9)), Some(&pending), 1, late).unwrap();
        assert_eq!(display.waiting, PeriodicWaiting::None);
        assert!(display.upcoming_runs.is_empty());
    }

    #[tokio::test]
    async fn the_view_counts_started_runs_only_for_periodic_resumes() {
        let (db, task, work) = rows().await;
        let now = at("2026-12-01T00:25:00Z");
        // A one-shot continuation has no periodic projection.
        assert!(
            periodic_view_on(
                &db,
                &task,
                &ScheduleSpec {
                    until: None,
                    ..spec(None)
                },
                now
            )
            .await
            .unwrap()
            .is_none()
        );
        // A second, queued run does not count until it starts.
        let mut second = work.clone().into_active_model();
        second.id = sea_orm::ActiveValue::NotSet;
        second.run_id = Set("second".into());
        second.occurrence_identity = Set("second".into());
        second.status = Set("queued".into());
        second.started_at = Set(None);
        second.scheduled_at = Set(Some(at("2026-12-01T00:20:00Z")));
        second.insert(&db).await.unwrap();
        let mut task = task.into_active_model();
        task.active_run_id = Set(Some("second".into()));
        task.next_run_at = Set(Some(at("2026-12-01T00:30:00Z")));
        let task = task.update(&db).await.unwrap();
        let (started, display) = periodic_view_on(&db, &task, &spec(Some(3)), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(started, 1);
        assert_eq!(display.waiting, PeriodicWaiting::SessionIdle);
        assert_eq!(display.upcoming_runs, runs(&["2026-12-01T00:30:00Z"]));
    }
}
