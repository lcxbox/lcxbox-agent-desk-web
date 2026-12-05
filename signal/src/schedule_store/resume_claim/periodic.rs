//! Periodic conversation continuations: a busy conversation merges due slots
//! into one waiting run, its first claim starts it and consumes them, and
//! settlement and run cancellation decide the task with the run count and
//! the end.
use super::super::entity;
use super::tests::{base_fixture, claim};
use super::*;
use crate::entity::{agent_schedule_run as run, agent_session as session_row};
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::schedule::{
    ScheduleRule, ScheduleSpec, ScheduleUntil, ScheduledRunStatus,
};
use desk_diagnose_core::{
    chat::{ChatMessage, ChatRole},
    session::{ActionIdentity, ExecutionState, PersistedAgentSession, TriggerOrigin},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, TransactionTrait,
};

const MINUTE: i64 = 60_000;

fn utc(ms: i64) -> String {
    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(ms)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

struct Periodic {
    store: ScheduleStore,
    queued: run::Model,
    row: session_row::Model,
    session: PersistedAgentSession,
    /// The first slot; slots fall every minute, three are due at creation.
    anchor: i64,
}

/// A periodic continuation whose first three slots are due, ending
/// `end_minutes` after its anchor, materialized into one queued run.
async fn periodic(max_runs: Option<u32>, end_minutes: i64) -> Periodic {
    let (store, task, row, session) = base_fixture().await;
    let now = store.database_time().await.unwrap();
    let anchor = (now - 150_000) / 1000 * 1000;
    let mut active: entity::ActiveModel = task.into();
    active.status = Set("active".into());
    active.spec_json = Set(serde_json::to_string(&ScheduleSpec {
        schema_version: 1,
        rule: ScheduleRule::Interval {
            every_seconds: 60,
            anchor_at: utc(anchor),
        },
        until: Some(ScheduleUntil {
            end_at: Some(utc(anchor + end_minutes * MINUTE)),
            max_runs,
        }),
    })
    .unwrap());
    active.next_run_at = Set(Some(anchor));
    let active = active.update(&store.db).await.unwrap();
    let queued = store
        .materialize_due(&active.schedule_id, active.revision)
        .await
        .unwrap()
        .unwrap();
    Periodic {
        store,
        queued,
        row,
        session,
        anchor,
    }
}

/// The run waits for the first slot only; the next two fell due meanwhile.
async fn waiting_since_first_slot(fixture: &Periodic) {
    let mut work: run::ActiveModel = fixture.queued.clone().into();
    work.scheduled_at = Set(Some(fixture.anchor));
    work.missed_count = Set(0);
    work.update(&fixture.store.db).await.unwrap();
    let task = fixture
        .store
        .read(1, &fixture.queued.schedule_id)
        .await
        .unwrap();
    let mut task: entity::ActiveModel = task.into();
    task.recurrence_cursor_at = Set(Some(fixture.anchor));
    task.next_run_at = Set(Some(fixture.anchor + MINUTE));
    task.update(&fixture.store.db).await.unwrap();
}

async fn save(fixture: &Periodic, session: &PersistedAgentSession) {
    let row = session_row::Entity::find_by_id(fixture.row.id)
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut row: session_row::ActiveModel = row.into();
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(&fixture.store.db).await.unwrap();
}

#[tokio::test]
async fn due_slots_merge_into_one_run_that_waits_until_the_end() {
    let fixture = periodic(None, 10).await;
    let Periodic {
        store,
        queued,
        anchor,
        ..
    } = &fixture;
    assert_eq!(queued.status, "queued");
    assert_eq!(queued.scheduled_at, Some(anchor + 2 * MINUTE));
    assert_eq!(queued.missed_count, 2);
    assert_eq!(queued.start_deadline, anchor + 10 * MINUTE);
    let task = store.read(1, &queued.schedule_id).await.unwrap();
    assert_eq!(task.active_run_id.as_deref(), Some(queued.run_id.as_str()));
    assert_eq!(task.next_run_at, Some(anchor + 3 * MINUTE));
    // Another slot falls due while the run waits: it stays on the calendar
    // cursor, and neither the scan nor materialization acts on it.
    waiting_since_first_slot(&fixture).await;
    let waiting = store.read(1, &queued.schedule_id).await.unwrap();
    assert!(store.due_candidates(0, 32).await.unwrap().is_empty());
    assert!(
        store
            .materialize_due(&waiting.schedule_id, waiting.revision)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(store.read(1, &queued.schedule_id).await.unwrap(), waiting);
    assert_eq!(
        run::Entity::find()
            .filter(run::Column::ScheduleId.eq(&queued.schedule_id))
            .all(&store.db)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn the_first_claim_consumes_the_slots_that_fell_due_while_it_waited() {
    let fixture = periodic(None, 10).await;
    waiting_since_first_slot(&fixture).await;
    let claimed = fixture
        .store
        .claim_conversation_resume(claim(&fixture.queued))
        .await
        .unwrap();
    assert_eq!(claimed.run.status, "running");
    assert_eq!(claimed.run.missed_count, 2);
    let task = fixture
        .store
        .read(1, &fixture.queued.schedule_id)
        .await
        .unwrap();
    assert_eq!(task.recurrence_cursor_at, Some(fixture.anchor + 2 * MINUTE));
    assert_eq!(task.next_run_at, Some(fixture.anchor + 3 * MINUTE));
    assert_eq!(
        task.active_run_id.as_deref(),
        Some(fixture.queued.run_id.as_str())
    );
}

/// A running owner service no longer holds a claim; admitted owner input
/// not yet claimed still does.
#[tokio::test]
async fn a_running_service_does_not_hold_a_claim_but_unclaimed_input_does() {
    for case in ["service", "unclaimed_input"] {
        let fixture = periodic(None, 10).await;
        let mut session = fixture.session.clone();
        if case == "service" {
            session.execution_state = ExecutionState::Executing {
                action: ActionIdentity::agent_exec(8, "ex_service", "gen-service"),
                run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
            };
        } else {
            session.conversation.push(ChatMessage::text(
                "owner-input",
                ChatRole::User,
                "check disk",
            ));
            session.latest_input_seq = 1;
        }
        save(&fixture, &session).await;
        let result = fixture
            .store
            .claim_conversation_resume(claim(&fixture.queued))
            .await;
        if case == "service" {
            let claimed = result.unwrap();
            assert_eq!(claimed.run.status, "running");
            assert_eq!(claimed.session.execution_state, session.execution_state);
        } else {
            assert!(matches!(result, Err(ScheduleStoreError::Conflict)));
        }
    }
}

/// The owner stopped a turn of their input and resumed the queue without new
/// input: the stopped input no longer holds the claim, and the run's
/// delegation group follows the conversation's current control revision.
#[tokio::test]
async fn a_claim_after_a_stop_and_queue_resume_uses_the_current_control_revision() {
    use crate::entity::agent_delegation_group as group_row;
    let fixture = periodic(None, 10).await;
    fixture
        .store
        .db
        .execute(
            &sea_orm::Schema::new(fixture.store.db.get_database_backend())
                .entity_table(group_row::Entity),
        )
        .await
        .unwrap();
    let mut session = fixture.session.clone();
    session.latest_input_seq = 1;
    session.conversation.push(
        desk_diagnose_core::model_message_labels::model_bound_user_message(
            "owner-input".into(),
            "Check the service".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
        )
        .unwrap(),
    );
    let now = fixture.store.database_time().await.unwrap();
    let txn = crate::db::begin_write(&fixture.store.db, session_row::Entity)
        .await
        .unwrap();
    let requirement = session.conversation.last().unwrap().clone();
    crate::agent_subagent_store::initialize_input_group_on(
        &txn,
        &mut session,
        requirement,
        None,
        None,
        now,
        Default::default(),
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // The owner turn claimed the input and was stopped; the stop and the
    // queue resume each advanced the control revision.
    session.conversation.last_mut().unwrap().turn_id = Some("stopped-owner-turn".into());
    session.control_revision += 2;
    save(&fixture, &session).await;
    let claimed = fixture
        .store
        .claim_conversation_resume(claim(&fixture.queued))
        .await
        .unwrap();
    assert_eq!(claimed.run.status, "running");
    let group = group_row::Entity::find()
        .filter(group_row::Column::GroupId.eq(claimed.session.delegation_group_id.clone().unwrap()))
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(
        claimed.session.delegation_group_id,
        session.delegation_group_id
    );
    assert_eq!(
        group.parent_control_revision,
        i64::try_from(session.control_revision).unwrap()
    );
}

/// While the owner's stop holds the conversation, its due slots merge into
/// the one waiting run as for any busy conversation; once the owner resumes
/// the queue, that run claims once and consumes them.
#[tokio::test]
async fn a_stopped_conversation_keeps_its_due_slots_until_the_queue_resumes() {
    let fixture = periodic(None, 10).await;
    waiting_since_first_slot(&fixture).await;
    let mut session = fixture.session.clone();
    session.main_stopped = true;
    session.stopped_at = Some(session.control_revision);
    save(&fixture, &session).await;
    assert!(matches!(
        fixture
            .store
            .claim_conversation_resume(claim(&fixture.queued))
            .await,
        Err(ScheduleStoreError::Conflict)
    ));
    let waiting = fixture
        .store
        .read(1, &fixture.queued.schedule_id)
        .await
        .unwrap();
    assert!(
        fixture
            .store
            .materialize_due(&waiting.schedule_id, waiting.revision)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        desk_agent_data_store::main_request::resume_queue_control(
            &mut session,
            fixture.session.control_revision,
            "2026-12-05T00:00:00Z",
        )
        .unwrap()
    );
    save(&fixture, &session).await;
    let claimed = fixture
        .store
        .claim_conversation_resume(claim(&fixture.queued))
        .await
        .unwrap();
    assert_eq!(claimed.run.run_id, fixture.queued.run_id);
    assert_eq!(claimed.run.missed_count, 2);
    assert_eq!(
        run::Entity::find()
            .filter(run::Column::ScheduleId.eq(&fixture.queued.schedule_id))
            .all(&fixture.store.db)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// A first claim passes an active goal only right after one of its
/// segments; after any other turn it yields to the goal.
#[tokio::test]
async fn a_first_claim_passes_an_active_goal_only_between_its_segments() {
    for origin in [
        TriggerOrigin::GoalContinuation,
        TriggerOrigin::ScheduledContinuation,
    ] {
        let fixture = periodic(None, 10).await;
        let goal = desk_diagnose_core::goal::GoalRun::new(
            "goal-1".into(),
            "source".into(),
            "1".into(),
            desk_diagnose_core::dynamic_run::AgentInputTarget::fixed("device-1".into()),
            "device-1".into(),
            "Finish the report".into(),
            "owner-input".into(),
            desk_diagnose_core::goal::GoalOpening::OwnerRequest,
            desk_diagnose_core::goal::GoalModelBinding {
                connection_id: "gateway".into(),
                connection_revision: 1,
                profile_revision: 1,
                model_id: "model".into(),
            },
            1,
            u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap(),
            desk_diagnose_core::goal::GoalLimits::default(),
        )
        .unwrap();
        let txn = fixture.store.db.begin().await.unwrap();
        crate::agent_goal_store::insert_on(&txn, &goal)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let mut session = fixture.session.clone();
        session.trigger_origin = origin;
        save(&fixture, &session).await;
        let result = fixture
            .store
            .claim_conversation_resume(claim(&fixture.queued))
            .await;
        if origin == TriggerOrigin::GoalContinuation {
            assert_eq!(result.unwrap().run.status, "running");
        } else {
            assert!(matches!(result, Err(ScheduleStoreError::Conflict)));
        }
    }
}

/// The last allowed run, the end and a pause reason each end a periodic
/// task when its run settles; otherwise it stays active for the next slot.
#[tokio::test]
async fn settlement_ends_a_periodic_task_after_its_last_run_its_end_or_a_pause_reason() {
    for case in ["more", "last", "ended", "unknown"] {
        let max_runs = if case == "last" { Some(1) } else { Some(3) };
        let fixture = periodic(max_runs, 10).await;
        let claimed = fixture
            .store
            .claim_conversation_resume(claim(&fixture.queued))
            .await
            .unwrap();
        if case == "ended" {
            // The run started before its end and settles after it.
            let task = fixture
                .store
                .read(1, &fixture.queued.schedule_id)
                .await
                .unwrap();
            let mut spec: ScheduleSpec = serde_json::from_str(&task.spec_json).unwrap();
            spec.until.as_mut().unwrap().end_at = Some(utc(fixture.anchor + 2 * MINUTE));
            let mut task: entity::ActiveModel = task.into();
            task.spec_json = Set(serde_json::to_string(&spec).unwrap());
            task.update(&fixture.store.db).await.unwrap();
        }
        let settled = fixture
            .store
            .finish_run(
                &claimed.run.run_id,
                "scheduler-a",
                claimed.run.lease_epoch,
                if case == "unknown" {
                    ScheduledRunStatus::OutcomeUnknown
                } else {
                    ScheduledRunStatus::Succeeded
                },
                None,
                None,
            )
            .await
            .unwrap();
        assert!(settled.failure_accounted, "{case}");
        let task = fixture
            .store
            .read(1, &fixture.queued.schedule_id)
            .await
            .unwrap();
        assert!(task.active_run_id.is_none(), "{case}");
        let failures: desk_diagnose_core::schedule::lifecycle::FailureState =
            serde_json::from_str(&task.failure_state_json).unwrap();
        if case == "more" {
            assert_eq!(task.status, "active");
            assert_eq!(task.next_run_at, Some(fixture.anchor + 3 * MINUTE));
        } else {
            assert_eq!(task.status, "completed", "{case}");
            assert_eq!(task.next_run_at, None, "{case}");
        }
        assert_eq!(
            failures
                .pause_reasons
                .contains(&desk_agent_protocol::schedule::SchedulePauseReason::UnknownSideEffect),
            case == "unknown"
        );
    }
}

/// The first cancellation of a waiting run drops the slots due meanwhile and
/// decides the task after that; a repeated one consumes nothing.
#[tokio::test]
async fn cancelling_a_run_drops_due_slots_once_and_ends_the_task_on_its_last_slot() {
    for end_minutes in [10, 3] {
        let fixture = periodic(None, end_minutes).await;
        waiting_since_first_slot(&fixture).await;
        let cancelled = fixture
            .store
            .cancel_run(1, &fixture.queued.run_id)
            .await
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");
        let task = fixture
            .store
            .read(1, &fixture.queued.schedule_id)
            .await
            .unwrap();
        assert!(task.active_run_id.is_none());
        assert_eq!(task.recurrence_cursor_at, Some(fixture.anchor + 2 * MINUTE));
        if end_minutes == 10 {
            assert_eq!(task.status, "active");
            assert_eq!(task.next_run_at, Some(fixture.anchor + 3 * MINUTE));
        } else {
            // The cancelled run waited on the last slot before the end.
            assert_eq!(task.status, "completed");
            assert_eq!(task.next_run_at, None);
        }
    }
    // A started run: only the first cancellation consumes.
    let fixture = periodic(None, 10).await;
    let claimed = fixture
        .store
        .claim_conversation_resume(claim(&fixture.queued))
        .await
        .unwrap();
    let rewind = || async {
        let task = fixture
            .store
            .read(1, &fixture.queued.schedule_id)
            .await
            .unwrap();
        let mut task: entity::ActiveModel = task.into();
        task.recurrence_cursor_at = Set(Some(fixture.anchor));
        task.next_run_at = Set(Some(fixture.anchor + MINUTE));
        task.update(&fixture.store.db).await.unwrap();
    };
    rewind().await;
    fixture
        .store
        .cancel_run(1, &claimed.run.run_id)
        .await
        .unwrap();
    let task = fixture
        .store
        .read(1, &fixture.queued.schedule_id)
        .await
        .unwrap();
    assert_eq!(task.next_run_at, Some(fixture.anchor + 3 * MINUTE));
    assert_eq!(
        task.active_run_id.as_deref(),
        Some(claimed.run.run_id.as_str())
    );
    rewind().await;
    fixture
        .store
        .cancel_run(1, &claimed.run.run_id)
        .await
        .unwrap();
    let task = fixture
        .store
        .read(1, &fixture.queued.schedule_id)
        .await
        .unwrap();
    assert_eq!(task.recurrence_cursor_at, Some(fixture.anchor));
    assert_eq!(task.next_run_at, Some(fixture.anchor + MINUTE));
}

/// The run context of a claimed run counts the started runs, this one
/// included, and is the last run on the final allowed run or past the end.
#[tokio::test]
async fn the_run_context_names_the_last_run_by_count_and_end() {
    for case in ["more", "last", "ended"] {
        let fixture = periodic(Some(if case == "last" { 1 } else { 3 }), 10).await;
        let claimed = fixture
            .store
            .claim_conversation_resume(claim(&fixture.queued))
            .await
            .unwrap();
        if case == "ended" {
            let task = fixture
                .store
                .read(1, &fixture.queued.schedule_id)
                .await
                .unwrap();
            let mut spec: ScheduleSpec = serde_json::from_str(&task.spec_json).unwrap();
            spec.until.as_mut().unwrap().end_at = Some(utc(fixture.anchor + 2 * MINUTE));
            let mut task: entity::ActiveModel = task.into();
            task.spec_json = Set(serde_json::to_string(&spec).unwrap());
            task.update(&fixture.store.db).await.unwrap();
        }
        let context =
            desk_agent_data_store::schedule::scheduled_run_on(&fixture.store.db, &claimed.session)
                .await
                .unwrap();
        assert_eq!(context.schedule_id, fixture.queued.schedule_id);
        assert_eq!(context.run_id, claimed.run.run_id);
        assert_eq!(context.run_number, 1);
        assert_eq!(context.is_last, case != "more", "{case}");
    }
}
