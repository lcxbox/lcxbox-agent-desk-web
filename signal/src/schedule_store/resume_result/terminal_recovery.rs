use super::*;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use desk_agent_protocol::AgentScope;
use desk_diagnose_core::chat::ChatMessage;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Schema};

async fn fixture(failed: bool) -> (ScheduleStore, run::Model, PersistedAgentSession) {
    let (store, queued, _, _) = super::super::resume_claim::tests::fixture().await;
    let schema = Schema::new(store.db.get_database_backend());
    store
        .db
        .execute(&schema.entity_table(agent_action_item::Entity))
        .await
        .unwrap();
    store
        .db
        .execute(&schema.entity_table(agent_exec_task::Entity))
        .await
        .unwrap();
    let claimed = store
        .claim_conversation_resume(super::super::ContinuationClaim {
            owner: 1,
            run_id: &queued.run_id,
            node_id: "original-node",
            lease_seconds: 90,
            policy_revision: 1,
            scope: AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
        })
        .await
        .unwrap();
    let mut session = claimed.session;
    session.conversation.push(
        ChatMessage::text("answer", ChatRole::Assistant, "durable answer")
            .with_turn_id(claimed.run.turn_id.clone()),
    );
    session.finish_turn(
        if failed {
            TurnState::Failed
        } else {
            TurnState::Idle
        },
        desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    );
    if failed {
        session.terminal_error = Some(AgentError {
            kind: desk_agent_protocol::AgentErrorKind::Internal,
            message: "synthetic committed failure".into(),
            retryable: true,
            safe_for_model: false,
            error_code: None,
        });
    }
    save_session(&store, &session).await;
    (store, claimed.run, session)
}

async fn save_session(store: &ScheduleStore, session: &PersistedAgentSession) {
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let projection = crate::agent_session_store::AgentSessionProjection::from_session(session);
    let mut row: agent_session::ActiveModel = row.into();
    crate::agent_session_store::apply_projection_to_active(&mut row, &projection);
    row.state_json = Set(session.encode_json_for_storage().unwrap());

    row.lease_deadline = Set(None);
    row.update(&store.db).await.unwrap();
}

async fn expire(store: &ScheduleStore, work: &run::Model) {
    let mut row: run::ActiveModel = work.clone().into();
    row.lease_deadline = Set(Some(store.database_time().await.unwrap() - 1));
    row.update(&store.db).await.unwrap();
}

#[tokio::test]
async fn ordinary_orphan_sweep_does_not_modify_scheduled_session_or_run() {
    let (store, work, mut session) = fixture(false).await;
    session.turn_state = TurnState::Running;
    save_session(&store, &session).await;
    expire(&store, &work).await;
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let original_run = run::Entity::find_by_id(work.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let original_task = store.read(1, &work.schedule_id).await.unwrap();
    let ordinary = crate::agent_session_store::SignalAgentSessionStore::new(store.db.clone());
    let now = desk_agent_data_store::datetime::utc_now();
    for stale_origin in [false, true] {
        let mut scanned = row.clone();
        if stale_origin {
            let mut snapshot = session.clone();
            desk_diagnose_core::ai_agent::scheduled_retrieval::restore_owner_retrieval(
                &mut snapshot,
            )
            .unwrap();
            snapshot.trigger_origin = TriggerOrigin::User;
            scanned.state_json = snapshot.encode_json_for_storage().unwrap();
        }
        assert!(!ordinary.settle_lapsed_session(&scanned, now).await.unwrap());
        assert_eq!(
            agent_session::Entity::find_by_id(row.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            row
        );
        assert_eq!(
            run::Entity::find_by_id(work.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            original_run
        );
        assert_eq!(
            store.read(1, &work.schedule_id).await.unwrap(),
            original_task
        );
    }
}

#[tokio::test]
async fn expired_terminal_results_are_recovered_once_without_another_attempt() {
    for failed in [false, true] {
        let (store, work, session) = fixture(failed).await;
        assert!(
            store
                .expired_continuation_candidates(0, 32)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .recover_committed_continuation(1, &work.run_id)
                .await
                .is_err()
        );
        assert!(
            store
                .recover_committed_continuation(2, &work.run_id)
                .await
                .is_err()
        );
        expire(&store, &work).await;
        assert_eq!(
            store
                .expired_continuation_candidates(0, 1)
                .await
                .unwrap()
                .len(),
            1
        );
        let report = desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap();
        assert_eq!(report.recovered, 1);
        let recovered = store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            recovered.status,
            if failed { "failed" } else { "succeeded" }
        );
        assert_eq!(recovered.lease_epoch, work.lease_epoch);
        assert_eq!(recovered.lease_owner, work.lease_owner);
        assert_eq!(recovered.attempt, 1);
        assert!(
            store
                .read(1, &work.schedule_id)
                .await
                .unwrap()
                .active_run_id
                .is_none()
        );
        assert_eq!(
            desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
                .await
                .unwrap()
                .scanned,
            0
        );
        let row = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let settled = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(settled.version, session.version + 1);
        let mut expected = session.clone();
        desk_diagnose_core::ai_agent::scheduled_retrieval::restore_owner_retrieval(&mut expected)
            .unwrap();
        expected.version = settled.version;
        assert_eq!(settled, expected);
    }
}

#[tokio::test]
async fn old_answers_and_still_running_sessions_are_not_terminal_evidence() {
    let (store, work, mut session) = fixture(false).await;
    expire(&store, &work).await;
    session.conversation.last_mut().unwrap().turn_id = Some("another-turn".into());
    save_session(&store, &session).await;
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .deferred,
        1
    );
    session.conversation.last_mut().unwrap().turn_id = Some(work.turn_id.clone());
    session.turn_state = TurnState::Running;
    session.execution_state.insert(ExecutionState::Interrupted {
        since: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    });
    save_session(&store, &session).await;
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .deferred,
        1
    );
    session.turn_state = TurnState::Idle;
    session.execution_state.insert(ExecutionState::Interrupted {
        since: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
    });
    save_session(&store, &session).await;
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .deferred,
        1
    );
    assert_eq!(
        store
            .read(1, &work.schedule_id)
            .await
            .unwrap()
            .active_run_id
            .as_deref(),
        Some(work.run_id.as_str())
    );
}

#[tokio::test]
async fn failed_recovery_transaction_keeps_the_original_slot_and_can_be_retried() {
    let (store, work, _) = fixture(false).await;
    expire(&store, &work).await;
    let task = store.read(1, &work.schedule_id).await.unwrap();
    let mut overflow: entity::ActiveModel = task.clone().into();
    overflow.revision = Set(i64::MAX);
    overflow.update(&store.db).await.unwrap();
    assert!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .is_err()
    );
    let current = run::Entity::find().one(&store.db).await.unwrap().unwrap();
    assert_eq!(current.status, "running");
    assert!(!current.failure_accounted);
    let mut restored: entity::ActiveModel = task.into();
    restored = restored.reset_all();
    restored.update(&store.db).await.unwrap();
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .recovered,
        1
    );
}

#[tokio::test]
async fn uncertain_action_blocks_terminal_recovery_even_with_a_committed_answer() {
    let (store, work, _) = fixture(false).await;
    expire(&store, &work).await;
    let now = desk_agent_data_store::datetime::utc_now();
    let action = agent_exec_task::ActiveModel {
        exec_request_id: Set("uncertain-action".into()),
        execution_generation: Set("generation".into()),
        conversation_id: Set(work.conversation_id.clone()),
        tool_call_id: Set("call".into()),
        target_connection_id: Set("edge".into()),
        target_device_id: Set("device-1".into()),
        status: Set("unknown".into()),
        disposition_json: Set(None),
        result_text: Set(None),
        event_id: Set("completion".into()),
        delivery_state: Set("pending".into()),
        deadline: Set(Some(now)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    assert!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .is_err()
    );
    let mut action: agent_exec_task::ActiveModel = action.into();
    action.status = Set("done".into());
    action.update(&store.db).await.unwrap();
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .recovered,
        1
    );
}

async fn permission_fixture() -> (ScheduleStore, run::Model, PersistedAgentSession) {
    let (store, work, mut session) = fixture(false).await;
    session
        .conversation
        .retain(|message| message.role != ChatRole::Assistant);
    session.permission_requests.push(serde_json::from_value(serde_json::json!({
        "schema_version":desk_diagnose_core::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION, "request_id":"crash-permission", "input_revision":session.input_revision,
        "state":"pending", "created_at":"2026-09-06T00:00:00Z", "items":[{
            "item_id":"read", "provider_id":"desktop.session", "tool_name":desk_diagnose_core::tool_names::INSPECT_DESKTOP_SESSION,
            "expected_effect":"read_device", "resource_scope":["target:current_device"],
            "operation_scope":["observe"], "suggested_ttl_seconds":120,
            "suggested_max_uses":1, "reason":"Inspect current device"
        }]
    })).unwrap());
    session.terminal_permission_request_id = Some("crash-permission".into());
    save_session(&store, &session).await;
    expire(&store, &work).await;
    (store, work, session)
}

#[tokio::test]
async fn committed_permission_pause_recovers_original_wait_without_new_attempt() {
    for state in [
        PermissionRequestState::Pending,
        PermissionRequestState::Approved,
        PermissionRequestState::PartiallyApproved,
        PermissionRequestState::Denied,
    ] {
        let (store, work, mut session) = permission_fixture().await;
        session.permission_requests[0].state = state;
        save_session(&store, &session).await;
        let before = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let task = store.read(1, &work.schedule_id).await.unwrap();
        assert_eq!(
            desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
                .await
                .unwrap()
                .recovered,
            1
        );
        let recovered = run::Entity::find_by_id(work.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.status, "awaiting_permission");
        assert_eq!(
            recovered.result_ref.as_deref(),
            Some("permission:crash-permission")
        );
        assert_eq!(recovered.attempt, work.attempt);
        assert_eq!(recovered.lease_epoch, work.lease_epoch);
        assert_eq!(recovered.started_at, work.started_at);
        assert!(recovered.lease_deadline.is_none());
        assert!(recovered.finished_at.is_none());
        assert!(!recovered.failure_accounted);
        assert_eq!(
            store.continuation_candidates(0, 32).await.unwrap(),
            vec![recovered]
        );
        let after = store.read(1, &work.schedule_id).await.unwrap();
        assert_eq!(after.active_run_id, task.active_run_id);
        assert_eq!(after.failure_state_json, task.failure_state_json);
        assert_eq!(
            agent_session::Entity::find_by_id(before.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            before
        );
        assert_eq!(
            desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
                .await
                .unwrap()
                .scanned,
            0
        );
    }
}

#[tokio::test]
async fn permission_recovery_requires_exact_current_durable_pause() {
    for invalid in 0..5 {
        let (store, work, mut session) = permission_fixture().await;
        match invalid {
            0 => session.terminal_permission_request_id = None,
            1 => session.terminal_permission_request_id = Some("different-request".into()),
            2 => session.permission_requests[0].state = PermissionRequestState::Withdrawn,
            3 => session.permission_requests[0].state = PermissionRequestState::Replaced,
            4 => {
                session.input_revision += 1;
                session
                    .begin_focus_epoch(session.input_revision, Vec::new())
                    .unwrap();
            }
            _ => unreachable!(),
        }
        PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap()).unwrap();
        save_session(&store, &session).await;
        let before = run::Entity::find_by_id(work.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let report = desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap();
        assert_eq!(report.recovered, 0);
        assert_eq!(report.deferred, 1);
        assert_eq!(
            run::Entity::find_by_id(work.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            before
        );
        assert_eq!(
            store
                .read(1, &work.schedule_id)
                .await
                .unwrap()
                .active_run_id
                .as_deref(),
            Some(work.run_id.as_str())
        );
    }
}

async fn interrupted_fixture(
    cancelled: bool,
) -> (ScheduleStore, run::Model, PersistedAgentSession) {
    let (store, work, mut session) = fixture(false).await;
    session.turn_state = TurnState::Running;
    session
        .conversation
        .retain(|message| message.turn_id.as_deref() != Some(work.turn_id.as_str()));
    save_session(&store, &session).await;
    expire(&store, &work).await;
    if cancelled {
        store.cancel_run(1, &work.run_id).await.unwrap();
    }
    (store, work, session)
}

#[tokio::test]
async fn model_only_interruption_and_cancellation_settle_once_without_reclaim() {
    for cancelled in [false, true] {
        let (store, work, session) = interrupted_fixture(cancelled).await;
        assert_eq!(
            desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
                .await
                .unwrap()
                .recovered,
            1
        );
        let result = store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result.status,
            if cancelled { "cancelled" } else { "failed" }
        );
        assert_eq!(
            result.error_kind.as_deref(),
            Some(if cancelled {
                "cancelled"
            } else {
                "executor_interrupted"
            })
        );
        assert_eq!(result.attempt, 1);
        assert_eq!(result.lease_epoch, work.lease_epoch);
        assert_eq!(result.started_at, work.started_at);
        assert!(result.failure_accounted);
        let row = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let after = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(after.turn_state, TurnState::Failed);
        assert_eq!(after.lease_token, session.lease_token);
        assert_eq!(after.input_revision, session.input_revision);
        assert_eq!(after.conversation, session.conversation);
        assert_eq!(after.version, session.version + 1);
        assert!(!after.terminal_error.unwrap().retryable);
        assert!(row.lease_deadline.is_none());
        let task = store.read(1, &work.schedule_id).await.unwrap();
        let failures: desk_diagnose_core::schedule::lifecycle::FailureState =
            serde_json::from_str(&task.failure_state_json).unwrap();
        assert_eq!(failures.consecutive_failures, if cancelled { 0 } else { 1 });
        assert!(task.active_run_id.is_none());
        assert_eq!(
            desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
                .await
                .unwrap()
                .scanned,
            0
        );
        assert_eq!(
            agent_session::Entity::find_by_id(row.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            row
        );
    }
}

#[tokio::test]
async fn interruption_rolls_back_session_and_run_if_task_settlement_fails() {
    let (store, work, _) = interrupted_fixture(false).await;
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let original_run = run::Entity::find_by_id(work.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let task = store.read(1, &work.schedule_id).await.unwrap();
    let mut changed: entity::ActiveModel = task.clone().into();
    changed.revision = Set(i64::MAX);
    changed.update(&store.db).await.unwrap();
    assert!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .is_err()
    );
    assert_eq!(
        agent_session::Entity::find_by_id(row.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        row
    );
    assert_eq!(
        run::Entity::find_by_id(work.id)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        original_run
    );
    let mut restored: entity::ActiveModel = task.into();
    restored.revision = Set(2);
    restored.update(&store.db).await.unwrap();
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .recovered,
        1
    );
}

#[tokio::test]
async fn interruption_preserves_live_lease_and_records_untracked_read_as_unavailable() {
    let (store, work, mut session) = interrupted_fixture(false).await;
    let original = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let mut live: agent_session::ActiveModel = original.clone().into();
    live.lease_deadline = Set(Some(
        desk_agent_data_store::datetime::utc_now()
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                2,
            )),
    ));
    live.update(&store.db).await.unwrap();
    assert!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .is_err()
    );
    session.conversation.push(
        ChatMessage::text("tool-proposal", ChatRole::Assistant, "")
            .with_turn_id(work.turn_id.clone()),
    );
    session.conversation.last_mut().unwrap().replay_disposition =
        Some(desk_diagnose_core::replay::ReplayDisposition::Unavailable {
            source_context_key: None,
            reason: desk_diagnose_core::replay::ReplayUnavailableReason::UnsupportedCodec,
        });
    session.conversation.last_mut().unwrap().tool_calls.push(
        desk_diagnose_core::chat::ToolCallRef {
            id: "unresolved-read".into(),
            name: desk_diagnose_core::tool_names::INSPECT_DESKTOP_SESSION.into(),
            arguments_json: "{}".into(),
        },
    );
    PersistedAgentSession::decode_json(&session.encode_json_for_storage().unwrap()).unwrap();
    save_session(&store, &session).await;
    let before = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let task = store.read(1, &work.schedule_id).await.unwrap();
    let mut overflow: entity::ActiveModel = task.clone().into();
    overflow.revision = Set(i64::MAX);
    overflow.update(&store.db).await.unwrap();
    assert!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .is_err()
    );
    assert_eq!(
        agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    let restored: entity::ActiveModel = task.into();
    restored.reset_all().update(&store.db).await.unwrap();
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .recovered,
        1
    );
    assert_eq!(
        store
            .read(1, &work.schedule_id)
            .await
            .unwrap()
            .active_run_id
            .as_deref(),
        None
    );
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let saved = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(saved.turn_state, TurnState::Failed);
    assert!(saved.unclosed_tool_call_ids().is_empty());
    let result = saved
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("unresolved-read"))
        .unwrap();
    assert!(result.text.contains("result is unavailable"));
    assert!(!result.text.contains("not executed"));
    let work = store
        .recover_committed_continuation(1, &work.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work.attempt, 1);
    assert_eq!(
        agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        row
    );
}

/// The main turn prepares a capability before it dispatches anything, so a
/// mutation without any preparation record was never sent: recovery closes
/// it as not executed. A tool outside the registry still blocks recovery.
#[tokio::test]
async fn untracked_mutations_close_as_not_executed_and_unknown_tools_block_recovery() {
    for tool in [
        desk_diagnose_core::exec_tools::EXEC_TOOL_NAME,
        "browser_open_page",
        "unregistered_tool",
    ] {
        let (store, work, mut session) = interrupted_fixture(false).await;
        let mut proposal = ChatMessage::text("proposal", ChatRole::Assistant, "")
            .with_turn_id(work.turn_id.clone());
        proposal.replay_disposition =
            Some(desk_diagnose_core::replay::ReplayDisposition::Unavailable {
                source_context_key: None,
                reason: desk_diagnose_core::replay::ReplayUnavailableReason::UnsupportedCodec,
            });
        proposal
            .tool_calls
            .push(desk_diagnose_core::chat::ToolCallRef {
                id: "untracked".into(),
                name: tool.into(),
                arguments_json: "{}".into(),
            });
        session.conversation.push(proposal);
        save_session(&store, &session).await;
        let before = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let recovered = store.recover_committed_continuation(1, &work.run_id).await;
        if tool == "unregistered_tool" {
            assert!(recovered.is_err());
            assert_eq!(
                agent_session::Entity::find()
                    .one(&store.db)
                    .await
                    .unwrap()
                    .unwrap(),
                before
            );
            assert_eq!(
                store
                    .read(1, &work.schedule_id)
                    .await
                    .unwrap()
                    .active_run_id
                    .as_deref(),
                Some(work.run_id.as_str())
            );
            continue;
        }
        assert_eq!(recovered.unwrap().unwrap().status, "failed", "{tool}");
        let saved = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&store.db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        assert!(saved.unclosed_tool_call_ids().is_empty());
        let result = saved
            .conversation
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("untracked"))
            .unwrap();
        assert!(result.text.starts_with("Not executed"), "{tool}");
    }
}

/// Server tools the loop answers itself keep a saved result and close an
/// unsaved one as unavailable, on the main conversation too.
#[tokio::test]
async fn internal_tools_of_a_scheduled_main_turn_keep_saved_results() {
    use desk_diagnose_core::{
        capability_disclosure::LOAD_CAPABILITY_DETAILS_TOOL_NAME,
        schedule::management_tools::{CANCEL, LIST},
    };
    let (store, work, mut session) = interrupted_fixture(false).await;
    let mut proposal =
        ChatMessage::text("proposal", ChatRole::Assistant, "").with_turn_id(work.turn_id.clone());
    proposal.replay_disposition =
        Some(desk_diagnose_core::replay::ReplayDisposition::Unavailable {
            source_context_key: None,
            reason: desk_diagnose_core::replay::ReplayUnavailableReason::UnsupportedCodec,
        });
    for (id, name) in [
        ("saved-describe", LOAD_CAPABILITY_DETAILS_TOOL_NAME),
        ("open-list", LIST),
        ("open-cancel", CANCEL),
    ] {
        proposal
            .tool_calls
            .push(desk_diagnose_core::chat::ToolCallRef {
                id: id.into(),
                name: name.into(),
                arguments_json: "{}".into(),
            });
    }
    let mut saved = ChatMessage::tool_result("describe-result", "saved-describe", "tool details");
    saved.turn_id = Some(work.turn_id.clone());
    session.conversation.extend([proposal, saved]);
    save_session(&store, &session).await;
    let recovered = store
        .recover_committed_continuation(1, &work.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "failed");
    let after = PersistedAgentSession::decode_json(
        &agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert!(after.unclosed_tool_call_ids().is_empty());
    let result = |id: &str| {
        after
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some(id))
            .map(|message| message.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(result("saved-describe"), vec!["tool details".to_owned()]);
    for id in ["open-list", "open-cancel"] {
        let texts = result(id);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("result is unavailable"), "{id}");
    }
}

/// Recovery reads only this turn's actions; a long conversation's earlier
/// actions do not count against its limit.
#[tokio::test]
async fn recovery_reads_only_the_turns_actions_of_a_long_conversation() {
    let (store, work, _) = interrupted_fixture(false).await;
    let now = desk_agent_data_store::datetime::utc_now();
    for index in 0..=desk_diagnose_core::action_facts::MAX_ACTION_FACTS {
        agent_action_item::ActiveModel {
            kind: Set("capability_work".into()),
            action_request_id: Set(format!("earlier-{index}")),
            conversation_id: Set(work.conversation_id.clone()),
            turn_id: Set("earlier-owner-turn".into()),
            tool_call_id: Set(format!("earlier-call-{index}")),
            actor_id: Set("1".into()),
            target_device_id: Set("device-1".into()),
            status: Set("done".into()),
            attempt: Set(1),
            draft_hash: Set("hash".into()),
            policy_revision: Set(1),
            is_side_effecting: Set(false),
            payload_json: Set("{}".into()),
            payload_schema_version: Set(1),
            completion_event_id: Set(format!("earlier-{index}:done")),
            completion_delivery_state: Set("delivered".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
    }
    assert_eq!(
        store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

/// An executor that stopped while its turn was saved at the approval
/// checkpoint is recovered like any interruption.
#[tokio::test]
async fn an_interrupted_approval_checkpoint_settles_once() {
    let (store, work, mut session) = interrupted_fixture(false).await;
    session.turn_state = TurnState::AwaitingApproval;
    save_session(&store, &session).await;
    let recovered = store
        .recover_committed_continuation(1, &work.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "failed");
    assert_eq!(
        recovered.error_kind.as_deref(),
        Some("executor_interrupted")
    );
    let after = PersistedAgentSession::decode_json(
        &agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert_eq!(after.turn_state, TurnState::Failed);
    assert!(after.scheduled_request.is_none());
}

/// A permission event committed before the loop saved its idle turn is the
/// turn's wait: recovery completes that save and parks the run.
#[tokio::test]
async fn an_unfinished_permission_pause_is_recovered_as_the_wait() {
    let (store, work, mut session) = permission_fixture().await;
    session.terminal_permission_request_id = None;
    session.turn_state = TurnState::Running;
    let mut proposal = ChatMessage::text("held-proposal", ChatRole::Assistant, "")
        .with_turn_id(work.turn_id.clone());
    proposal.replay_disposition =
        Some(desk_diagnose_core::replay::ReplayDisposition::Unavailable {
            source_context_key: None,
            reason: desk_diagnose_core::replay::ReplayUnavailableReason::UnsupportedCodec,
        });
    proposal
        .tool_calls
        .push(desk_diagnose_core::chat::ToolCallRef {
            id: "read".into(),
            name: desk_diagnose_core::tool_names::INSPECT_DESKTOP_SESSION.into(),
            arguments_json: "{}".into(),
        });
    session.conversation.push(proposal);
    session.awaiting_permission = Some(Box::new(desk_diagnose_core::session::AwaitingPermission {
        tool_call_id: "read".into(),
        request_id: "crash-permission".into(),
        issuing_message_id: "held-proposal".into(),
        ..Default::default()
    }));
    assert_eq!(
        desk_diagnose_core::schedule::permission_wait::unfinished_pause(&session).as_deref(),
        Some("crash-permission")
    );
    save_session(&store, &session).await;
    assert_eq!(
        desk_agent_data_store::schedule::scan_committed_recovery_once(&store, 0)
            .await
            .unwrap()
            .recovered,
        1
    );
    let recovered = run::Entity::find_by_id(work.id)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "awaiting_permission");
    assert_eq!(
        recovered.result_ref.as_deref(),
        Some("permission:crash-permission")
    );
    assert_eq!(recovered.attempt, work.attempt);
    assert!(!recovered.failure_accounted);
    let after = PersistedAgentSession::decode_json(
        &agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap();
    assert_eq!(after.turn_state, TurnState::Idle);
    assert_eq!(
        after.terminal_permission_request_id.as_deref(),
        Some("crash-permission")
    );
    assert_eq!(after.handled_input_seq, after.latest_input_seq);
    assert!(after.scheduled_request.is_some());
}

/// A committed answer or failure settles as committed although the owner
/// cancelled the run after the turn saved it.
#[tokio::test]
async fn a_committed_result_settles_although_a_cancellation_came_later() {
    for failed in [false, true] {
        let (store, work, session) = fixture(failed).await;
        let cancelled = store.cancel_run(1, &work.run_id).await.unwrap();
        assert!(cancelled.cancel_requested_at.is_some());
        assert!(!cancelled.failure_accounted);
        let settled = if failed {
            // The executor finishes with its live lease.
            store
                .finish_failed_continuation(
                    ContinuationLease {
                        owner: 1,
                        run_id: &work.run_id,
                        node_id: "original-node",
                        run_epoch: work.lease_epoch,
                        session_token: session.lease_token,
                    },
                    session.terminal_error.as_ref().unwrap(),
                )
                .await
                .unwrap()
        } else {
            // Another instance recovers it after the lease expired.
            expire(&store, &work).await;
            store
                .recover_committed_continuation(1, &work.run_id)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(settled.status, if failed { "failed" } else { "succeeded" });
        assert!(settled.failure_accounted);
        assert!(
            store
                .read(1, &work.schedule_id)
                .await
                .unwrap()
                .active_run_id
                .is_none()
        );
    }
}

/// A turn that ended while its own action's outcome stayed unknown settles
/// as outcome unknown and releases the conversation.
#[tokio::test]
async fn a_turn_ending_with_only_unknown_outcomes_settles_as_outcome_unknown() {
    use desk_diagnose_core::session::ActionIdentity;
    for failed in [false, true] {
        let (store, work, mut session) = fixture(failed).await;
        let now = desk_agent_data_store::datetime::utc_now();
        let task = agent_exec_task::ActiveModel {
            exec_request_id: Set("unknown-action".into()),
            execution_generation: Set("generation".into()),
            conversation_id: Set(work.conversation_id.clone()),
            tool_call_id: Set("call".into()),
            target_connection_id: Set("edge".into()),
            target_device_id: Set("device-1".into()),
            status: Set("unknown".into()),
            disposition_json: Set(None),
            result_text: Set(None),
            event_id: Set("completion".into()),
            delivery_state: Set("pending".into()),
            deadline: Set(Some(now)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        session.execution_state = ExecutionState::OutcomeUnknown {
            action: ActionIdentity::agent_exec(task.id, "unknown-action", "generation"),
            placeholder_message_id: "unknown-placeholder".into(),
            since: "2026-09-06T00:00:00Z".into(),
        };
        save_session(&store, &session).await;
        expire(&store, &work).await;
        let settled = store
            .recover_committed_continuation(1, &work.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, "outcome_unknown", "failed: {failed}");
        assert_eq!(settled.error_kind.as_deref(), Some("outcome_unknown"));
        let after = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&store.db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        assert!(after.scheduled_request.is_none());
        assert_eq!(after.execution_state, session.execution_state);
        let task = store.read(1, &work.schedule_id).await.unwrap();
        assert!(task.active_run_id.is_none());
    }
}

#[tokio::test]
async fn untracked_read_with_a_persisted_result_is_preserved_during_cancellation() {
    let (store, work, mut session) = interrupted_fixture(true).await;
    let unavailable = desk_diagnose_core::replay::ReplayDisposition::Unavailable {
        source_context_key: None,
        reason: desk_diagnose_core::replay::ReplayUnavailableReason::UnsupportedCodec,
    };
    let mut proposal = ChatMessage::text("read-proposal", ChatRole::Assistant, "")
        .with_turn_id(work.turn_id.clone());
    proposal.replay_disposition = Some(unavailable.clone());
    proposal
        .tool_calls
        .push(desk_diagnose_core::chat::ToolCallRef {
            id: "completed-read".into(),
            name: desk_diagnose_core::tool_names::INSPECT_DESKTOP_SESSION.into(),
            arguments_json: "{}".into(),
        });
    let mut result = ChatMessage::tool_result(
        "original-read-result",
        "completed-read",
        "original saved observation",
    );
    result.turn_id = Some(work.turn_id.clone());
    result.replay_disposition = Some(unavailable);
    session.conversation.extend([proposal, result]);
    save_session(&store, &session).await;
    let original_messages = session.conversation.clone();
    let recovered = store
        .recover_committed_continuation(1, &work.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.status, "cancelled");
    let row = agent_session::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let saved = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert_eq!(saved.conversation, original_messages);
    assert!(saved.unclosed_tool_call_ids().is_empty());
    let task = store.read(1, &work.schedule_id).await.unwrap();
    let failures: desk_diagnose_core::schedule::lifecycle::FailureState =
        serde_json::from_str(&task.failure_state_json).unwrap();
    assert_eq!(failures.consecutive_failures, 0);
}

/// A running owner service holds neither the settlement of a scheduled run's
/// answer nor the recovery of its interrupted turn; the service keeps running
/// and the binding's release restores the owner request.
#[tokio::test]
async fn a_running_owner_service_holds_neither_settlement_nor_recovery() {
    use desk_diagnose_core::session::{ActionIdentity, ExecutionState, TriggerOrigin};
    for interrupted in [false, true] {
        let (store, queued, _, mut source) = super::super::resume_claim::tests::fixture().await;
        let schema = Schema::new(store.db.get_database_backend());
        for statement in [
            schema.entity_table(agent_action_item::Entity),
            schema.entity_table(agent_exec_task::Entity),
        ] {
            store.db.execute(&statement).await.unwrap();
        }
        let now = desk_agent_data_store::datetime::utc_now();
        let service = agent_exec_task::ActiveModel {
            exec_request_id: Set("owner-service".into()),
            execution_generation: Set("service-generation".into()),
            conversation_id: Set("source".into()),
            tool_call_id: Set("service-call".into()),
            target_connection_id: Set("edge".into()),
            target_device_id: Set("device-1".into()),
            status: Set(crate::agent_exec_store::STATUS_RUNNING.into()),
            disposition_json: Set(None),
            result_text: Set(None),
            event_id: Set("service-completion".into()),
            delivery_state: Set("pending".into()),
            run_mode: Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into()),
            deadline: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        let service_work = agent_action_item::ActiveModel {
            kind: Set("capability_work".into()),
            action_request_id: Set("owner-service".into()),
            exec_request_id: Set(Some("owner-service".into())),
            conversation_id: Set("source".into()),
            turn_id: Set("owner-turn".into()),
            tool_call_id: Set("service-call".into()),
            actor_id: Set("1".into()),
            target_device_id: Set("device-1".into()),
            status: Set(crate::capability_grant_store::CAPABILITY_WORK_DISPATCHING.into()),
            attempt: Set(1),
            draft_hash: Set("hash".into()),
            policy_revision: Set(1),
            is_side_effecting: Set(true),
            payload_json: Set("{}".into()),
            payload_schema_version: Set(1),
            completion_event_id: Set("service-call:done".into()),
            completion_delivery_state: Set("pending".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        source.adopt_trigger(TriggerOrigin::User, "owner-turn");
        source.execution_state = ExecutionState::Executing {
            action: ActionIdentity::agent_exec(service.id, "owner-service", "service-generation"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
        };
        save_session(&store, &source).await;
        let claimed = store
            .claim_conversation_resume(super::super::ContinuationClaim {
                owner: 1,
                run_id: &queued.run_id,
                node_id: "original-node",
                lease_seconds: 90,
                policy_revision: 1,
                scope: AgentScope {
                    granted: vec![],
                    expires_at: None,
                    policy_name: None,
                },
            })
            .await
            .unwrap();
        let mut session = claimed.session;
        if !interrupted {
            session.conversation.push(
                ChatMessage::text("answer", ChatRole::Assistant, "service sampled")
                    .with_turn_id(claimed.run.turn_id.clone()),
            );
            session.finish_turn(
                TurnState::Idle,
                desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            );
        }
        save_session(&store, &session).await;
        expire(&store, &claimed.run).await;
        let settled = store
            .recover_committed_continuation(1, &claimed.run.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            settled.status,
            if interrupted { "failed" } else { "succeeded" }
        );
        let mut after = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&store.db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        assert!(after.scheduled_request.is_none());
        assert_eq!(after.execution_state, source.execution_state);
        assert_eq!(
            agent_exec_task::Entity::find_by_id(service.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            service
        );
        assert_eq!(
            agent_action_item::Entity::find_by_id(service_work.id)
                .one(&store.db)
                .await
                .unwrap()
                .unwrap(),
            service_work
        );
        // The service's delivered result continues the owner's request.
        after.adopt_trigger(TriggerOrigin::WorkContinuation, "service-result");
        assert!(after.owner_request_turn(), "interrupted: {interrupted}");
    }
}
