#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
mod goal_snapshot;
use super::*;
use crate::{agent_session_store::SignalAgentSessionStore, entity::agent_exec_task};
use desk_diagnose_core::{dynamic_run::BackgroundTaskState, seam::WaitOutcome};

mod egress;

async fn age(f: &Fixture, seconds: i64) {
    let mut row: agent_capability_dispatch_outbox::ActiveModel = f.outbox().await.into();
    row.created_at = Set(desk_agent_data_store::datetime::utc_now()
        - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_secs(
            seconds,
        )));
    row.update(&f.store.db).await.unwrap();
}

async fn promote(f: &Fixture) -> bool {
    f.store
        .promote_computer_background(
            &f.plan.execution_generation,
            &f.session.conversation_id,
            &f.session.actor_id,
            &f.session.device_id,
        )
        .await
        .unwrap()
}

async fn prepare_delivery(f: &Fixture) {
    let schema = Schema::new(f.store.db.get_database_backend());
    f.store
        .db
        .execute(schema.entity_table(agent_exec_task::Entity).if_not_exists())
        .await
        .unwrap();
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut state = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    // The production publisher prunes an expired follow-up without calling a model.
    state.scope_snapshot.expires_at = Some(desk_utils::datetime::rfc3339(
        jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1),
    ));
    let mut row: agent_session::ActiveModel = row.into();
    row.state_json = Set(state.encode_json_for_storage().unwrap());
    row.update(&f.store.db).await.unwrap();
}

#[tokio::test]
async fn selectable_background_stays_in_the_root_snapshot_and_cancels_the_original_device() {
    use sea_orm::TransactionTrait;
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new_for_input_target(
        file_db(&dir.path().join("selectable-background.db")).await,
        "actor-1",
        false,
        false,
        false,
        None,
        None,
        true,
    )
    .await;
    assert!(f.session.device_id.is_empty());
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(
        f.store
            .promote_computer_background(
                &f.plan.execution_generation,
                &f.session.conversation_id,
                &f.session.actor_id,
                "device-1"
            )
            .await
            .unwrap()
    );
    let sessions = SignalAgentSessionStore::new(f.store.db.clone());
    let snapshot = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.background_tasks.len(), 1);
    let task = &snapshot.background_tasks[0];
    assert_eq!(task.device_id, "device-1");
    assert_eq!(task.task.call_id, f.call.id);
    assert_eq!(task.state, BackgroundTaskState::Running);
    assert!(matches!(
        f.store
            .wait_computer_result(
                &f.plan.action_request_id,
                &f.plan.execution_generation,
                "run-1",
                "actor-1",
                ""
            )
            .await
            .unwrap(),
        Some(WaitOutcome::StillRunning)
    ));

    let stopped = f
        .store
        .request_computer_background_cancel(
            &f.plan.action_request_id,
            "run-1",
            "actor-1",
            "",
            "owner-stop",
            "Stop the original action",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped.device_id, "device-1");
    assert_eq!(stopped.state, BackgroundTaskState::CancelRequested);
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::failed(&f.plan),
        )
        .await
        .unwrap();
    let outcome = f
        .store
        .wait_computer_result(
            &f.plan.action_request_id,
            &f.plan.execution_generation,
            "run-1",
            "actor-1",
            "",
        )
        .await
        .unwrap()
        .unwrap();
    let WaitOutcome::FailedWithReceipt {
        event_id,
        data_envelope,
        ..
    } = outcome
    else {
        panic!("original receipt was not returned")
    };
    assert_eq!(
        data_envelope.provenance.source_object_id.as_deref(),
        Some(format!("device-1:{}", f.call.id).as_str())
    );
    assert!(
        f.store
            .consume_computer_result(&event_id, "run-1", "actor-1", "")
            .await
            .unwrap()
    );

    let txn = f.store.db.begin().await.unwrap();
    assert!(
        crate::capability_grant_store::computer_background::list_on(
            &txn,
            "run-1",
            "other-owner",
            "",
            jiff::Timestamp::now().as_millisecond() as u64
        )
        .await
        .unwrap()
        .is_empty()
    );
    txn.rollback().await.unwrap();
    assert!(
        f.store
            .request_computer_background_cancel(
                &f.plan.action_request_id,
                "other-run",
                "actor-1",
                "",
                "other-stop",
                "Redirect"
            )
            .await
            .is_err()
    );
    assert_eq!(
        agent_action_item::Entity::find()
            .count(&f.store.db)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn original_background_requires_acceptance_and_budget_without_another_work_or_grant_use() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(file_db(&dir.path().join("background.db")).await).await;
    f.bind().await;
    assert!(!promote(&f).await);
    f.accept().await.unwrap();
    assert!(!promote(&f).await);
    age(&f, 9).await;
    let work_before = agent_action_item::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(promote(&f).await);
    let first = f.outbox().await;
    assert!(first.computer_background_json.is_some());
    assert!(promote(&f).await);
    assert_eq!(first, f.outbox().await);
    assert_eq!(
        work_before,
        agent_action_item::Entity::find()
            .one(&f.store.db)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        agent_action_item::Entity::find()
            .count(&f.store.db)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        agent_capability_grant::Entity::find()
            .one(&f.store.db)
            .await
            .unwrap()
            .unwrap()
            .remaining_uses,
        0
    );
    assert!(matches!(
        f.store
            .wait_computer_result(
                &f.plan.action_request_id,
                &f.plan.execution_generation,
                "run-1",
                "actor-1",
                "device-1"
            )
            .await
            .unwrap(),
        Some(WaitOutcome::StillRunning)
    ));
    assert!(
        f.store
            .promote_computer_background(
                &f.plan.execution_generation,
                "other",
                "actor-1",
                "device-1"
            )
            .await
            .is_err()
    );
    assert!(
        f.store
            .claim_dispatch(
                &f.plan.execution_generation,
                jiff::Timestamp::now().as_millisecond() as u64
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn owner_snapshot_advances_on_background_and_result_without_invalidating_execution_cas() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(file_db(&dir.path().join("snapshot.db")).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    let sessions = SignalAgentSessionStore::new(f.store.db.clone());
    let before = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let first = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(first.background_tasks.is_empty());
    assert!(
        sessions
            .read_agent_snapshot_for_subject("run-1", "other", "device-1")
            .await
            .unwrap()
            .is_none()
    );
    age(&f, 9).await;
    assert!(promote(&f).await);
    let running = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(running.session.seq > first.session.seq);
    assert_eq!(running.background_tasks.len(), 1);
    assert_eq!(running.background_tasks[0].task.call_id, f.call.id);
    assert_eq!(
        running.background_tasks[0].state,
        BackgroundTaskState::Running
    );
    assert!(running.background_tasks[0].supports_cancel);
    let again = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.session.seq, running.session.seq);
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::failed(&f.plan),
        )
        .await
        .unwrap();
    let done = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(done.session.seq > running.session.seq);
    assert_eq!(done.background_tasks[0].state, BackgroundTaskState::Failed);
    let after = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            before.version,
            before.lease_token,
            before.state_json,
            before.updated_at
        ),
        (
            after.version,
            after.lease_token,
            after.state_json,
            after.updated_at
        )
    );
}

#[tokio::test]
async fn original_publisher_recovers_crash_preserves_receipt_and_consumes_only_after_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("publisher.db");
    let f = Fixture::new(file_db(&path).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    prepare_delivery(&f).await;
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::verified(&f.plan),
        )
        .await
        .unwrap();
    let original = f
        .store
        .read_computer_result(&f.plan.execution_generation, "run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    let reopened = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rw",
        path.display()
    ))
    .await
    .unwrap();
    let store = SignalCapabilityGrantStore::new(reopened.clone());
    reopened.execute_unprepared("CREATE TRIGGER refuse_completion BEFORE UPDATE ON agent_session BEGIN SELECT RAISE(ABORT, 'synthetic save failure'); END").await.unwrap();
    store.publish_computer_results_once().await.unwrap();
    assert_eq!(
        agent_action_item::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state,
        "pending"
    );
    reopened
        .execute_unprepared("DROP TRIGGER refuse_completion")
        .await
        .unwrap();
    store.publish_computer_results_once().await.unwrap();
    let row = agent_session::Entity::find()
        .one(&reopened)
        .await
        .unwrap()
        .unwrap();
    let state = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(state.version, row.version);
    assert!(state.execution_state.waitable_task().is_none());
    assert!(state.unclosed_tool_call_ids().is_empty());
    assert!(state.pending_auto_triggers.is_empty());
    let message = state
        .conversation
        .iter()
        .find(|message| message.message_id == original.work.completion_event_id)
        .unwrap();
    assert_eq!(message.text, original.output.content);
    assert_eq!(message.tool_call_id.as_deref(), Some(f.call.id.as_str()));
    assert_eq!(
        message.data_envelope.as_ref(),
        Some(&original.receipt.envelope)
    );
    assert_eq!(
        agent_action_item::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state,
        "consumed"
    );
    store.publish_computer_results_once().await.unwrap();
    assert_eq!(
        row,
        agent_session::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap()
    );
}

#[actix_web::test]
async fn start_completion_publisher_delivers_computer_action_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loop-publisher.db");
    let f = Fixture::new(file_db(&path).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    prepare_delivery(&f).await;
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::verified(&f.plan),
        )
        .await
        .unwrap();
    let reopened = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rw",
        path.display()
    ))
    .await
    .unwrap();
    crate::agent_background_task_store::start_completion_publisher(reopened.clone());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = agent_action_item::Entity::find()
            .one(&reopened)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state;
        if state == "consumed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "start_completion_publisher did not deliver receipt, last state={state}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn pending_receipt_after_a_full_invalid_page_is_not_starved() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::new(file_db(&dir.path().join("paged-publisher.db")).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    prepare_delivery(&f).await;
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::verified(&f.plan),
        )
        .await
        .unwrap();
    let original = agent_action_item::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    // Negative synthetic keys place corrupt legacy rows before the valid row
    // without changing its frozen original identity or any transport binding.
    for index in 1..=129 {
        let mut invalid: agent_action_item::ActiveModel = original.clone().into();
        invalid = invalid.reset_all();
        invalid.id = Set(-index);
        invalid.action_request_id = Set(format!("invalid-{index}"));
        invalid.exec_request_id = Set(None);
        invalid.claim_token = Set(None);
        invalid.completion_event_id = Set(format!("invalid-event-{index}"));
        invalid.insert(&f.store.db).await.unwrap();
    }
    f.store.publish_computer_results_once().await.unwrap();
    assert_eq!(
        agent_action_item::Entity::find_by_id(original.id)
            .one(&f.store.db)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state,
        "consumed"
    );
    assert_eq!(
        agent_action_item::Entity::find()
            .filter(agent_action_item::Column::Id.lt(0))
            .filter(agent_action_item::Column::CompletionDeliveryState.eq("pending"))
            .count(&f.store.db)
            .await
            .unwrap(),
        129
    );
}

#[tokio::test]
async fn independent_snapshot_connections_converge_without_changing_the_runtime_lease() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("concurrent-snapshots.db");
    let f = Fixture::new(file_db(&path).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    let before = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut jobs = Vec::new();
    for _ in 0..8 {
        let db = crate::config::test_support::Database::connect(format!(
            "sqlite://{}?mode=rw",
            path.display()
        ))
        .await
        .unwrap();
        jobs.push(tokio::spawn(async move {
            let snapshot = SignalAgentSessionStore::new(db.clone())
                .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
                .await
                .unwrap()
                .unwrap();
            db.close().await.unwrap();
            assert_eq!(
                snapshot.background_tasks[0].state,
                BackgroundTaskState::Running
            );
            snapshot.session.seq
        }));
    }
    let mut sequences = Vec::new();
    for job in jobs {
        sequences.push(job.await.unwrap());
    }
    assert!(sequences.iter().all(|seq| *seq == sequences[0]));
    let after = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.state_json, after.state_json);
    assert_eq!(before.version, after.version);
    assert_eq!(before.lease_token, after.lease_token);
    assert_eq!(before.lease_deadline, after.lease_deadline);
    assert_eq!(before.updated_at, after.updated_at);
}

#[tokio::test]
async fn expired_background_becomes_reconcilable_unknown_then_accepts_original_late_failure() {
    use desk_diagnose_core::{
        chat::ChatMessage,
        session::{ActionIdentity, ExecutionState, TurnState, WorkKind},
    };
    let dir = tempfile::tempdir().unwrap();
    let mut f = Fixture::new(file_db(&dir.path().join("expiry.db")).await).await;
    f.plan.timeout_ms = 10_000;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    prepare_delivery(&f).await;
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    session.conversation.push(ChatMessage::tool_result(
        "running",
        &f.call.id,
        "background action is running",
    ));
    session.execution_state = ExecutionState::Executing {
        action: ActionIdentity::new(
            f.plan.work_id.parse().unwrap(),
            &f.plan.action_request_id,
            &f.plan.execution_generation,
            WorkKind::ComputerAction,
        ),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    };
    session.finish_turn(
        TurnState::Idle,
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    let mut active: agent_session::ActiveModel = row.into();
    active.state_json = Set(session.encode_json_for_storage().unwrap());
    active.update(&f.store.db).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    f.store.publish_computer_results_once().await.unwrap();
    let unknown_row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let unknown = PersistedAgentSession::decode_json(&unknown_row.state_json).unwrap();
    assert!(matches!(
        unknown.execution_state,
        ExecutionState::OutcomeUnknown { .. }
    ));
    let message = unknown
        .conversation
        .iter()
        .find(|message| message.message_id == "running")
        .unwrap();
    assert_eq!(
        message.data_envelope.as_ref().unwrap().content.size_bytes(),
        message.text.len() as u64
    );
    let sessions = SignalAgentSessionStore::new(f.store.db.clone());
    let snapshot = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.background_tasks[0].state,
        BackgroundTaskState::OutcomeUnknown
    );
    assert!(snapshot.session.unresolved_action.is_some());
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::failed(&f.plan),
        )
        .await
        .unwrap();
    f.store.publish_computer_results_once().await.unwrap();
    let done = sessions
        .read_agent_snapshot_for_subject("run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.background_tasks[0].state, BackgroundTaskState::Failed);
    assert!(done.session.seq > snapshot.session.seq);
    assert!(done.session.unresolved_action.is_none());
    assert_eq!(
        agent_action_item::Entity::find()
            .one(&f.store.db)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state,
        "consumed"
    );
}

/// A promoted background Computer Action with its verified result accepted.
async fn accepted_background(path: &std::path::Path) -> Fixture {
    let f = Fixture::new(file_db(path).await).await;
    f.bind().await;
    f.accept().await.unwrap();
    age(&f, 9).await;
    assert!(promote(&f).await);
    let schema = Schema::new(f.store.db.get_database_backend());
    f.store
        .db
        .execute(schema.entity_table(agent_exec_task::Entity).if_not_exists())
        .await
        .unwrap();
    f.store
        .accept_computer_completion(
            "host-original",
            "device-1",
            &f.plan.execution_generation,
            &completion::verified(&f.plan),
        )
        .await
        .unwrap();
    // The publisher settles the lapsed dispatching turn before delivering.
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    SignalAgentSessionStore::new(f.store.db.clone())
        .settle_lapsed_session(&row, desk_agent_data_store::datetime::utc_now())
        .await
        .unwrap();
    f
}

async fn session_state(f: &Fixture) -> PersistedAgentSession {
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    PersistedAgentSession::decode_json(&row.state_json).unwrap()
}

/// With automatic follow-up off, a Computer Action result is written without a
/// trigger.
#[tokio::test]
async fn with_automatic_follow_up_off_a_computer_result_is_only_written() {
    let dir = tempfile::tempdir().unwrap();
    let f = accepted_background(&dir.path().join("off.db")).await;
    crate::automation_policy::set_auto_trigger_for_test(&f.store.db, false).await;
    assert_eq!(
        f.store
            .deliver_computer_result(&f.plan.execution_generation)
            .await
            .unwrap(),
        crate::agent_session_store::EventAppend::Appended
    );
    let state = session_state(&f).await;
    assert!(state.pending_auto_triggers.is_empty());
    let original = f
        .store
        .read_computer_result(&f.plan.execution_generation, "run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        state
            .conversation
            .iter()
            .any(|message| message.message_id == original.work.completion_event_id)
    );
}

/// Under a scheduled binding a Computer Action result is written without a
/// trigger: the run's settlement needs no continuation.
#[tokio::test]
async fn under_a_scheduled_binding_a_computer_result_is_only_written() {
    let dir = tempfile::tempdir().unwrap();
    let f = accepted_background(&dir.path().join("bound.db")).await;
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut bound = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    bound.trigger_origin = desk_diagnose_core::session::TriggerOrigin::ScheduledContinuation;
    bound.current_request_id = Some("run".into());
    bound.scheduled_request = Some(Box::new(
        desk_diagnose_core::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "run".into(),
            execution_target: desk_diagnose_core::dynamic_run::AgentInputTarget::fixed(
                "device-1".into(),
            ),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    let mut row: agent_session::ActiveModel = row.into();
    row.state_json = Set(bound.encode_json_for_storage().unwrap());
    row.update(&f.store.db).await.unwrap();
    assert_eq!(
        f.store
            .deliver_computer_result(&f.plan.execution_generation)
            .await
            .unwrap(),
        crate::agent_session_store::EventAppend::Appended
    );
    let state = session_state(&f).await;
    assert!(state.pending_auto_triggers.is_empty());
    assert!(state.scheduled_request.is_some());
    let original = f
        .store
        .read_computer_result(&f.plan.execution_generation, "run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        state
            .conversation
            .iter()
            .any(|message| message.message_id == original.work.completion_event_id)
    );
}

/// A trigger written while the switch was on is pruned by the publisher once the
/// switch is off; the result stays and the delivery is consumed without a model.
#[tokio::test]
async fn turning_automatic_follow_up_off_prunes_a_written_computer_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let f = accepted_background(&dir.path().join("prune.db")).await;
    assert_eq!(
        f.store
            .deliver_computer_result(&f.plan.execution_generation)
            .await
            .unwrap(),
        crate::agent_session_store::EventAppend::Appended
    );
    // The chain spent its budget: with the switch on, the publisher would drop
    // the trigger with a limit notice; off, it drops it silently.
    let row = agent_session::Entity::find()
        .one(&f.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut spent = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    spent.automation_turns_used = 20;
    let mut row: agent_session::ActiveModel = row.into();
    row.state_json = Set(spent.encode_json_for_storage().unwrap());
    row.update(&f.store.db).await.unwrap();
    let before = session_state(&f).await;
    assert_eq!(before.pending_auto_triggers.len(), 1);
    crate::automation_policy::set_auto_trigger_for_test(&f.store.db, false).await;
    f.store.publish_computer_results_once().await.unwrap();
    let state = session_state(&f).await;
    assert!(state.pending_auto_triggers.is_empty());
    // No follow-up turn was claimed.
    assert_eq!(state.trigger_origin, before.trigger_origin);
    assert_eq!(state.turn_state, before.turn_state);
    assert_eq!(state.automation_turns_used, before.automation_turns_used);
    assert_eq!(state.conversation.len(), before.conversation.len());
    // No limit notice: the trigger was dropped by the switch, not the budget.
    assert_eq!(state.context_notices, before.context_notices);
    let original = f
        .store
        .read_computer_result(&f.plan.execution_generation, "run-1", "actor-1", "device-1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        state
            .conversation
            .iter()
            .any(|message| message.message_id == original.work.completion_event_id)
    );
    assert_eq!(
        agent_action_item::Entity::find()
            .one(&f.store.db)
            .await
            .unwrap()
            .unwrap()
            .completion_delivery_state,
        "consumed"
    );
}
