use super::*;
use crate::agent_exec_store::SignalAgentExecStore;
use desk_diagnose_core::{
    action_result::ActionResultOrigin,
    chat::{ToolCall, ToolCallRef},
};

async fn fixture(db: DatabaseConnection) -> (ScheduleStore, String, String) {
    let (store, run, dispatch) = fixture_for(db, true).await;
    (store, run.unwrap(), dispatch)
}

/// The original command dispatched by a scheduled continuation, or with
/// `scheduled` false by the owner's own turn `turn-1`.
async fn fixture_for(
    db: DatabaseConnection,
    scheduled: bool,
) -> (ScheduleStore, Option<String>, String) {
    let mut call = ToolCall {
        id: "original-command".into(),
        name: desk_diagnose_core::command_confirmation::COMMAND_TOOL.into(),
        arguments_json: r#"{"schema_version":2,"shell":"bash","command":"pwd","timeout_ms":60000}"#
            .into(),
    };
    call.arguments_json =
        desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
            &call.name,
            serde_json::from_str(&call.arguments_json).unwrap(),
        )
        .unwrap();
    let destination = DestinationIdentity::Model {
        connection_id: "model-1".into(),
        connection_revision: 1,
        model_id: "test".into(),
        profile_revision: 1,
    };
    let user = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "user-1".into(),
        "Show the working directory".into(),
        destination.clone(),
    )
    .unwrap();
    let mut session = owner_session(&db, user.clone()).await;
    let mut proposal = ChatMessage::agent_tool_calls(
        "command-proposal",
        "Run the approved command",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    );
    proposal.turn_id = Some("turn-1".into());
    proposal.data_envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                &proposal.text,
            ))
            .build(),
        user.data_envelope.as_ref(),
        &call.id,
        "test_model_output",
        false,
    )
    .unwrap();
    session.conversation.push(proposal);
    let row = agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut row: agent_session::ActiveModel = row.into();
    row.actor_id = Set("1".into());
    row.lease_token = Set(session.lease_token as i64);
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(&db).await.unwrap();
    if scheduled {
        claim_original(&db, &mut session).await;
    } else {
        lifecycle_tables(&db).await;
    }
    let exec = SignalAgentExecStore::new(db.clone());
    // Separate table IDs deliberately differ; a previous known command must not
    // block the current occurrence or be mistaken for its capability work ID.
    exec.create(
        "old-command",
        "old-generation",
        "run-1",
        "old-call",
        "old-host",
        "device-1",
        desk_agent_data_store::datetime::utc_now(),
    )
    .await
    .unwrap();
    exec.mark_unsent("old-generation").await.unwrap();
    let registry = desk_diagnose_core::ai_agent::ai_agent_provider_registry();
    let mut origin = ActionResultOrigin::capture(&registry, &session, &call).unwrap();
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    let context = desk_diagnose_core::command_completion::CommandCompletionContext::capture(
        &session,
        destination,
        now,
        60000,
    )
    .unwrap();
    origin.retention.expires_at_unix_ms = context.expires_at_unix_ms;
    origin.command_completion = Some(context);
    let capability = registry.capability_for_tool(&call.name).unwrap();
    let mut permission = grant(1);
    permission.policy_revision = session.policy_revision;
    permission.actor_id = "1".into();
    permission.provider_id = origin.provider_id.clone();
    permission.capability_id = capability.wire.capability_id.clone();
    permission.tool_name = call.name.clone();
    permission.effect = CapabilityEffect::ExecuteCommand;
    permission.risk_tier = CapabilityRiskTier::R3;
    permission.use_policy = CapabilityGrantUsePolicy::OneShotExact;
    let digest = format!("{:x}", Sha256::digest(call.arguments_json.as_bytes()));
    permission.canonical_input_digest_sha256 = Some(digest.clone());
    permission.issued_at_unix_ms = now - 1;
    permission.expires_at_unix_ms = now + 300000;
    let store = SignalCapabilityGrantStore::new(db.clone());
    store.issue(&permission).await.unwrap();
    let call_id = desk_diagnose_core::native_ids::background_action(
        "run-1",
        session.current_turn_id.as_deref().unwrap(),
        &call.id,
    );
    let request = || {
        let mut input = request(
            &call_id,
            &call.arguments_json,
            &digest,
            &permission.resource_scope,
            &permission.operation_scope,
            1,
        );
        input.turn_id = session.current_turn_id.as_deref().unwrap();
        input.call.actor_id = "1";
        input.call.policy_revision = session.policy_revision;
        input.call.provider_id = &permission.provider_id;
        input.call.capability_id = &permission.capability_id;
        input.call.tool_name = &call.name;
        input.call.effect = permission.effect;
        input.call.risk_tier = permission.risk_tier;
        input.call.now_unix_ms = now;
        input
    };
    store.prepare(request()).await.unwrap();
    let DispatchIntentResult::Recorded { dispatch_id, .. } =
        store.record_dispatch_intent(request()).await.unwrap()
    else {
        panic!("missing intent")
    };
    store
        .claim_command_dispatch(
            &dispatch_id,
            now,
            "host",
            "run-1",
            &call.id,
            (60000, desk_agent_protocol::exec::ExecRunMode::Foreground),
            &[],
            &origin,
            None,
        )
        .await
        .unwrap();
    (
        ScheduleStore::new(db),
        session.current_request_id,
        dispatch_id,
    )
}

#[tokio::test]
async fn scheduled_command_recovery_uses_original_exec_identity_and_atomic_receipts() {
    for mode in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("command.db")).await;
        let (store, run_id, generation) = fixture(db.clone()).await;
        let exec = SignalAgentExecStore::new(db.clone());
        let native = desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
            outcome: desk_agent_protocol::AgentOutcome::Err(desk_agent_protocol::AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "original command failed".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        };
        if mode == 1 {
            exec.mark_running(&generation).await.unwrap();
        }
        if mode >= 2 {
            exec.finalize("host", &generation, &native).await.unwrap();
        }
        if mode == 3 {
            let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
            let (output, receipt) = exec.command_result(&command).await.unwrap().unwrap();
            let row = agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let mut saved = PersistedAgentSession::decode_json(&row.state_json).unwrap();
            let mut result = ChatMessage::tool_result(
                "foreground-result",
                &command.tool_call_id,
                output.content,
            );
            result.turn_id = saved.current_turn_id.clone();
            result.data_envelope = Some(receipt.envelope);
            saved.conversation.push(result);
            crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
                .save(&mut saved)
                .await
                .unwrap();
        }
        let original = agent_schedule_run::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut expired: agent_schedule_run::ActiveModel = original.clone().into();
        expired.lease_deadline = Set(Some(jiff::Timestamp::now().as_millisecond() - 1));
        if mode == 0 {
            expired.cancel_requested_at = Set(Some(jiff::Timestamp::now().as_millisecond()));
        }
        expired.update(&db).await.unwrap();
        let mut expired: agent_session::ActiveModel = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .into();
        expired.lease_deadline = Set(None);
        expired.update(&db).await.unwrap();
        let before = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let outbox = agent_capability_dispatch_outbox::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
        assert_ne!(command.id, outbox.work_id);
        let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
        let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
        assert_eq!(
            sessions
                .deliver_work_completion_with_envelope(
                    "run-1",
                    command.id,
                    desk_diagnose_core::session::WorkKind::AgentExec,
                    &command.event_id,
                    &generation,
                    &command.tool_call_id,
                    &command.exec_request_id,
                    "not delivered outside schedule settlement",
                    None,
                    desk_diagnose_core::seam::ToolOutputFormat::Text,
                    Default::default(),
                    None,
                    &now,
                )
                .await
                .unwrap(),
            crate::agent_session_store::EventAppend::Busy
        );
        assert_eq!(
            sessions
                .mark_execution_unknown("run-1", &generation, &command.tool_call_id, false, &now)
                .await
                .unwrap(),
            crate::agent_session_store::EventAppend::Busy
        );
        assert_eq!(
            agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            before
        );
        if mode == 2 {
            let mut changed = PersistedAgentSession::decode_json(&before.state_json).unwrap();
            let proposal = changed
                .conversation
                .iter_mut()
                .find(|message| !message.tool_calls.is_empty())
                .unwrap();
            let call = &mut proposal.tool_calls[0];
            let mut arguments: serde_json::Value =
                serde_json::from_str(&call.arguments_json).unwrap();
            arguments["command"] = serde_json::json!("hostname");
            call.arguments_json =
                desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
                    &call.name, arguments,
                )
                .unwrap();
            let mut tampered: agent_session::ActiveModel = before.clone().into();
            tampered.state_json = Set(changed.encode_json_for_storage().unwrap());
            tampered.update(&db).await.unwrap();
            assert!(
                store
                    .recover_committed_continuation(1, &run_id)
                    .await
                    .is_err()
            );
            assert_eq!(
                agent_capability_dispatch_outbox::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                outbox
            );
            assert_eq!(
                exec.find_by_generation(&generation)
                    .await
                    .unwrap()
                    .unwrap()
                    .delivery_state,
                crate::agent_exec_store::DELIVERY_PENDING
            );
            let restored: agent_session::ActiveModel = before.clone().into();
            restored.reset_all().update(&db).await.unwrap();
            let task = store.read(1, &original.schedule_id).await.unwrap();
            let mut overflow: agent_schedule::ActiveModel = task.clone().into();
            overflow.revision = Set(i64::MAX);
            overflow.update(&db).await.unwrap();
            assert!(
                store
                    .recover_committed_continuation(1, &run_id)
                    .await
                    .is_err()
            );
            assert_eq!(
                agent_session::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                before
            );
            assert_eq!(
                agent_capability_dispatch_outbox::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                outbox
            );
            let restored: agent_schedule::ActiveModel = task.into();
            restored.reset_all().update(&db).await.unwrap();
        }
        let recovered = store
            .recover_committed_continuation(1, &run_id)
            .await
            .unwrap()
            .unwrap();
        let row = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let projected = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        assert_eq!(row.version, before.version + 1);
        assert!(projected.unclosed_tool_call_ids().is_empty());
        assert_eq!(recovered.attempt, 1);
        assert_eq!(recovered.lease_epoch, original.lease_epoch);
        if mode == 1 {
            assert_eq!(recovered.status, "running");
            assert!(
                matches!(&projected.execution_state, ExecutionState::Executing { action, .. } if action.kind == desk_diagnose_core::session::WorkKind::AgentExec && action.work_id == command.id)
            );
            assert!(
                store
                    .recover_committed_continuation(1, &run_id)
                    .await
                    .is_err()
            );
            assert_eq!(
                agent_session::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                row
            );
            exec.finalize("host", &generation, &native).await.unwrap();
            exec.publish_once().await.unwrap();
            assert_eq!(
                agent_session::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                row
            );
            assert_eq!(
                store
                    .recover_committed_continuation(1, &run_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );
        } else {
            assert_eq!(
                recovered.status,
                if mode == 0 {
                    "outcome_unknown"
                } else {
                    "failed"
                }
            );
            assert_eq!(
                matches!(
                    projected.execution_state,
                    ExecutionState::OutcomeUnknown { .. }
                ),
                mode == 0
            );
            assert_eq!(
                store
                    .recover_committed_continuation(1, &run_id)
                    .await
                    .unwrap()
                    .unwrap(),
                recovered
            );
            assert_eq!(
                agent_session::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                row
            );
        }
        assert!(
            store
                .read(1, &original.schedule_id)
                .await
                .unwrap()
                .active_run_id
                .is_none()
        );
        if mode != 0 {
            assert_eq!(
                exec.find_by_generation(&generation)
                    .await
                    .unwrap()
                    .unwrap()
                    .delivery_state,
                crate::agent_exec_store::DELIVERY_CONSUMED
            );
            let settled = agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sessions
                    .deliver_work_completion_with_envelope(
                        "run-1",
                        command.id,
                        desk_diagnose_core::session::WorkKind::AgentExec,
                        &command.event_id,
                        &generation,
                        &command.tool_call_id,
                        &command.exec_request_id,
                        "stale publisher snapshot",
                        None,
                        desk_diagnose_core::seam::ToolOutputFormat::Text,
                        Default::default(),
                        None,
                        &now,
                    )
                    .await
                    .unwrap(),
                crate::agent_session_store::EventAppend::AlreadyPresent
            );
            exec.publish_once().await.unwrap();
            assert_eq!(
                agent_session::Entity::find()
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap(),
                settled
            );
        }
        assert_eq!(
            agent_capability_grant::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .remaining_uses,
            0
        );
        assert_eq!(agent_exec_task::Entity::find().count(&db).await.unwrap(), 2);
    }
}

/// A recovered background command keeps its task while its row is in flight,
/// even after a restart marked its outbox unknown or its dispatch deadline
/// passed before the reconcile ran; only the reconcile's expiry makes it
/// unknown. A running background command is a resident service: it does not
/// hold the interrupted run, which settles while the service keeps running.
#[tokio::test]
async fn scheduled_background_command_recovery_follows_its_task_row() {
    use sea_orm::sea_query::Expr;
    for case in ["restarted", "deadline_passed", "expired"] {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("background.db")).await;
        let (store, run_id, generation) = fixture(db.clone()).await;
        let exec = SignalAgentExecStore::new(db.clone());
        let past = desk_agent_data_store::datetime::utc_now()
            - desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                1,
            ));
        crate::entity::agent_exec_task::Entity::update_many()
            .col_expr(
                crate::entity::agent_exec_task::Column::RunMode,
                Expr::value(crate::agent_exec_store::RUN_MODE_BACKGROUND),
            )
            .exec(&db)
            .await
            .unwrap();
        match case {
            "restarted" => {
                SignalCapabilityGrantStore::new(db.clone())
                    .recover_unfinished_dispatches_after_restart(
                        jiff::Timestamp::now().as_millisecond() as u64,
                    )
                    .await
                    .unwrap();
            }
            _ => {
                exec.mark_running(&generation).await.unwrap();
                crate::entity::agent_exec_task::Entity::update_many()
                    .col_expr(
                        crate::entity::agent_exec_task::Column::Deadline,
                        Expr::value(Some(past)),
                    )
                    .filter(
                        crate::entity::agent_exec_task::Column::ExecutionGeneration.eq(&generation),
                    )
                    .exec(&db)
                    .await
                    .unwrap();
                if case == "expired" {
                    assert!(
                        exec.expire_unconfirmed_background(
                            &generation,
                            desk_agent_data_store::datetime::utc_now()
                        )
                        .await
                        .unwrap()
                    );
                }
            }
        }
        let original = agent_schedule_run::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut expired: agent_schedule_run::ActiveModel = original.into();
        expired.lease_deadline = Set(Some(jiff::Timestamp::now().as_millisecond() - 1));
        expired.update(&db).await.unwrap();
        let mut expired: agent_session::ActiveModel = agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .into();
        expired.lease_deadline = Set(None);
        expired.update(&db).await.unwrap();

        let recovered = store
            .recover_committed_continuation(1, &run_id)
            .await
            .unwrap()
            .unwrap();
        let projected = PersistedAgentSession::decode_json(
            &agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .state_json,
        )
        .unwrap();
        let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
        assert!(projected.unclosed_tool_call_ids().is_empty(), "{case}");
        if case == "expired" {
            assert_eq!(recovered.status, "outcome_unknown", "{case}");
            assert!(
                matches!(
                    projected.execution_state,
                    ExecutionState::OutcomeUnknown { .. }
                ),
                "{case}"
            );
        } else {
            assert_eq!(recovered.status, "failed", "{case}");
            assert!(
                projected
                    .execution_state
                    .is_background_task(&command.exec_request_id),
                "{case}"
            );
            assert!(
                projected.execution_state.awaited_tasks().is_empty(),
                "{case}"
            );
        }
    }
}

async fn expire_leases(db: &DatabaseConnection) {
    let original = agent_schedule_run::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut expired: agent_schedule_run::ActiveModel = original.into();
    expired.lease_deadline = Set(Some(jiff::Timestamp::now().as_millisecond() - 1));
    expired.update(db).await.unwrap();
    let mut expired: agent_session::ActiveModel = agent_session::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    expired.lease_deadline = Set(None);
    expired.update(db).await.unwrap();
}

async fn stored_session(db: &DatabaseConnection) -> PersistedAgentSession {
    PersistedAgentSession::decode_json(
        &agent_session::Entity::find()
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .state_json,
    )
    .unwrap()
}

async fn rewrite_session(db: &DatabaseConnection, session: &PersistedAgentSession) {
    let mut row: agent_session::ActiveModel = agent_session::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .into();
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(db).await.unwrap();
}

/// The executor of a scheduled turn stops while `read_task_output` and
/// `stop_task` calls on its running command are open: before the stop
/// intent was written, after it, and after both results were saved.
/// Recovery never fails and never calls the tools again: a saved result
/// stays, an open read is unavailable and an open stop follows the stop
/// intent of the original command task row.
#[tokio::test]
async fn scheduled_task_tool_recovery_keeps_results_and_follows_the_task_row() {
    use desk_diagnose_core::session::task_control_recovery::{
        RECOVERED_READ_UNAVAILABLE, RECOVERED_STOP_NOT_RECORDED,
    };
    for case in ["before_intent", "after_intent", "after_result"] {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("task-tools.db")).await;
        let (store, run_id, generation) = fixture(db.clone()).await;
        let exec = SignalAgentExecStore::new(db.clone());
        exec.mark_running(&generation).await.unwrap();
        let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
        let task = command.exec_request_id.clone();
        let mut session = stored_session(&db).await;
        let proposal = session
            .conversation
            .iter_mut()
            .find(|message| !message.tool_calls.is_empty())
            .unwrap();
        for (id, name) in [("read", "read_task_output"), ("stop", "stop_task")] {
            proposal.tool_calls.push(ToolCallRef {
                id: id.into(),
                name: name.into(),
                arguments_json: serde_json::json!({ "background_task_id": task }).to_string(),
            });
        }
        if case == "after_result" {
            for (id, text) in [("read", "saved output"), ("stop", "saved stop")] {
                let mut result = ChatMessage::tool_result(format!("{id}-result"), id, text);
                result.turn_id = session.current_turn_id.clone();
                session.conversation.push(result);
            }
        }
        rewrite_session(&db, &session).await;
        if case != "before_intent" {
            let mut stopped: agent_exec_task::ActiveModel = command.clone().into();
            stopped.cancel_requested_at = Set(Some(desk_agent_data_store::datetime::utc_now()));
            stopped.cancel_requested_by = Set(Some("1".into()));
            stopped.update(&db).await.unwrap();
        }
        let task_row = exec.find_by_generation(&generation).await.unwrap().unwrap();
        expire_leases(&db).await;

        let recovered = store
            .recover_committed_continuation(1, &run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.status, "running", "{case}");
        let projected = stored_session(&db).await;
        assert!(projected.unclosed_tool_call_ids().is_empty(), "{case}");
        let result = |call: &str| -> Vec<String> {
            projected
                .conversation
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(call))
                .map(|message| message.text.clone())
                .collect()
        };
        match case {
            "before_intent" => {
                assert_eq!(result("read"), [RECOVERED_READ_UNAVAILABLE]);
                assert_eq!(result("stop"), [RECOVERED_STOP_NOT_RECORDED]);
            }
            "after_intent" => {
                assert_eq!(result("read"), [RECOVERED_READ_UNAVAILABLE]);
                assert_eq!(
                    result("stop"),
                    [desk_diagnose_core::wait_tools::stop_requested_content(
                        &task
                    )]
                );
            }
            _ => {
                assert_eq!(result("read"), ["saved output"]);
                assert_eq!(result("stop"), ["saved stop"]);
            }
        }
        // No tool ran again: the task row, including its stop intent, and
        // the original dispatch are unchanged.
        assert_eq!(
            exec.find_by_generation(&generation).await.unwrap().unwrap(),
            task_row,
            "{case}"
        );
        assert_eq!(
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            1
        );
    }
}

/// A scheduled turn whose step asked for `calls`, claimed and saved with no
/// preparation, dispatch or command task.
async fn undispatched_step(db: &DatabaseConnection, calls: Vec<ToolCallRef>) -> String {
    let destination = DestinationIdentity::Model {
        connection_id: "model-1".into(),
        connection_revision: 1,
        model_id: "test".into(),
        profile_revision: 1,
    };
    let user = desk_diagnose_core::model_message_labels::model_bound_user_message(
        "user-1".into(),
        "Start the development server".into(),
        destination,
    )
    .unwrap();
    let mut session = owner_session(db, user.clone()).await;
    let issuing = calls[0].id.clone();
    let mut proposal = ChatMessage::agent_tool_calls("step", "Run the command", calls);
    proposal.turn_id = Some("turn-1".into());
    proposal.data_envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                &proposal.text,
            ))
            .build(),
        user.data_envelope.as_ref(),
        &issuing,
        "test_model_output",
        false,
    )
    .unwrap();
    session.conversation.push(proposal);
    let row = agent_session::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut row: agent_session::ActiveModel = row.into();
    row.actor_id = Set("1".into());
    row.lease_token = Set(session.lease_token as i64);
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(db).await.unwrap();
    claim_original(db, &mut session).await;
    session.current_request_id.unwrap()
}

/// A scheduled turn refuses a `run_in_background` command before any
/// authorization. The executor stops before or after that refusal was
/// saved; recovery writes or keeps the same refusal, dispatches nothing and
/// settles the occurrence. A foreground command without any preparation
/// record was never sent: recovery closes it as not executed.
#[tokio::test]
async fn scheduled_refused_service_recovers_before_and_after_its_refusal_was_saved() {
    let service = r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#;
    for case in ["unsaved", "saved", "foreground"] {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("refused.db")).await;
        let call = ToolCallRef {
            id: "service".into(),
            name: desk_diagnose_core::command_confirmation::COMMAND_TOOL.into(),
            arguments_json: if case == "foreground" {
                r#"{"shell":"bash","command":"npm test","timeout_ms":1000}"#.into()
            } else {
                service.into()
            },
        };
        let run_id = undispatched_step(&db, vec![call]).await;
        if case == "saved" {
            let mut session = stored_session(&db).await;
            assert!(session.close_refused_service("service").unwrap());
            rewrite_session(&db, &session).await;
        }
        expire_leases(&db).await;
        let store = ScheduleStore::new(db.clone());
        let recovered = store
            .recover_committed_continuation(1, &run_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(recovered.status, "running", "{case}");
        let projected = stored_session(&db).await;
        assert!(projected.unclosed_tool_call_ids().is_empty(), "{case}");
        let results: Vec<_> = projected
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some("service"))
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(results.len(), 1, "{case}");
        if case == "foreground" {
            assert!(results[0].starts_with("Not executed"));
        } else {
            assert_eq!(
                results[0],
                desk_diagnose_core::exec_tools::SCHEDULED_SERVICE_REFUSED,
                "{case}"
            );
        }
        assert_eq!(projected.execution_state, ExecutionState::None);
        for count in [
            agent_action_item::Entity::find().count(&db).await.unwrap(),
            agent_capability_dispatch_outbox::Entity::find()
                .count(&db)
                .await
                .unwrap(),
            agent_exec_task::Entity::find().count(&db).await.unwrap(),
        ] {
            assert_eq!(count, 0, "{case}");
        }
    }
}

/// Two services in one scheduled step: the turn refused the first and gave
/// the second the step's skip note, then the executor stopped after saving
/// the step. Recovery keeps both results and settles the occurrence.
#[tokio::test]
async fn scheduled_recovery_keeps_the_skip_note_of_a_second_refused_service() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(&dir.path().join("refused-pair.db")).await;
    let service = |id: &str| ToolCallRef {
        id: id.into(),
        name: desk_diagnose_core::command_confirmation::COMMAND_TOOL.into(),
        arguments_json: r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#
            .into(),
    };
    let run_id = undispatched_step(&db, vec![service("service"), service("second")]).await;
    let mut session = stored_session(&db).await;
    assert!(session.close_refused_service("service").unwrap());
    session.conversation.push(ChatMessage::tool_result(
        "second-skipped",
        "second",
        desk_diagnose_core::exec_tools::PRIOR_COMMAND_NOT_RUN,
    ));
    rewrite_session(&db, &session).await;
    expire_leases(&db).await;
    let recovered = ScheduleStore::new(db.clone())
        .recover_committed_continuation(1, &run_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(recovered.status, "running");
    let projected = stored_session(&db).await;
    assert!(projected.unclosed_tool_call_ids().is_empty());
    for (call, text) in [
        (
            "service",
            desk_diagnose_core::exec_tools::SCHEDULED_SERVICE_REFUSED,
        ),
        (
            "second",
            desk_diagnose_core::exec_tools::PRIOR_COMMAND_NOT_RUN,
        ),
    ] {
        assert_eq!(
            projected
                .conversation
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(call))
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            [text]
        );
    }
    assert_eq!(agent_exec_task::Entity::find().count(&db).await.unwrap(), 0);
}

/// The owner's turn loses its executor after its command settled on a device
/// other than the conversation's own, with the call's result unsaved. The
/// ordinary recovery answers the call from the command task with its
/// original receipt; the publisher then recognizes that result as delivered,
/// adds nothing and the next owner input is free to start.
#[tokio::test]
async fn an_orphaned_command_result_keeps_its_original_receipt_for_the_publisher() {
    use sea_orm::sea_query::Expr;
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(&dir.path().join("orphan.db")).await;
    let (_, _, generation) = fixture_for(db.clone(), false).await;
    let exec = SignalAgentExecStore::new(db.clone());
    exec.finalize(
        "host",
        &generation,
        &desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
            outcome: desk_agent_protocol::AgentOutcome::Err(desk_agent_protocol::AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "original command failed".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        },
    )
    .await
    .unwrap();
    // The command ran on another device than the conversation's.
    agent_action_item::Entity::update_many()
        .col_expr(
            agent_action_item::Column::TargetDeviceId,
            Expr::value("device-2"),
        )
        .exec(&db)
        .await
        .unwrap();
    agent_exec_task::Entity::update_many()
        .col_expr(
            agent_exec_task::Column::TargetDeviceId,
            Expr::value("device-2"),
        )
        .filter(agent_exec_task::Column::ExecutionGeneration.eq(&generation))
        .exec(&db)
        .await
        .unwrap();
    let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
    let (output, receipt) = exec.command_result(&command).await.unwrap().unwrap();
    let mut lapsed: agent_session::ActiveModel = agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .into();
    lapsed.lease_deadline = Set(Some(
        desk_agent_data_store::datetime::utc_now() - std::time::Duration::from_secs(1),
    ));
    let lapsed = lapsed.update(&db).await.unwrap();
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    assert!(
        sessions
            .settle_lapsed_session(&lapsed, desk_agent_data_store::datetime::utc_now())
            .await
            .unwrap()
    );
    let recovered = stored_session(&db).await;
    let results: Vec<_> = recovered
        .conversation
        .iter()
        .filter(|message| message.tool_call_id.as_deref() == Some(command.tool_call_id.as_str()))
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].message_id, command.event_id);
    assert_eq!(results[0].text, output.content);
    assert_eq!(results[0].data_envelope.as_ref(), Some(&receipt.envelope));
    assert_eq!(recovered.execution_state, ExecutionState::None);
    assert!(!recovered.turn_state.is_active());

    exec.publish_once().await.unwrap();
    assert_eq!(
        exec.find_by_generation(&generation)
            .await
            .unwrap()
            .unwrap()
            .delivery_state,
        crate::agent_exec_store::DELIVERY_CONSUMED
    );
    let published = stored_session(&db).await;
    assert_eq!(published.conversation, recovered.conversation);
    assert!(published.pending_auto_triggers.is_empty());
    // Nothing of the command holds the next owner input back.
    assert!(published.execution_state.unknown().is_none());
    assert!(!published.has_native_wait());
    assert!(!published.turn_state.is_active());
}

/// A scheduled turn's own command outlives its brief wait and finishes only
/// after the turn ended. Its result is written without a continuation,
/// whether the publisher or a settlement attempt comes first, and the
/// occurrence then settles.
#[tokio::test]
async fn a_scheduled_turns_late_command_result_is_only_written() {
    for publisher_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("late.db")).await;
        let (store, run_id, generation) = fixture(db.clone()).await;
        let exec = SignalAgentExecStore::new(db.clone());
        exec.mark_running(&generation).await.unwrap();
        let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
        // The turn tracked the command in the background and ended.
        let mut session = stored_session(&db).await;
        let mut running = ChatMessage::background_task_running(
            "command-running",
            &command.tool_call_id,
            &command.exec_request_id,
            desk_agent_protocol::exec::ExecRunMode::Foreground,
        );
        running.turn_id = session.current_turn_id.clone();
        session.conversation.push(running);
        session.execution_state = ExecutionState::Executing {
            action: desk_diagnose_core::session::ActionIdentity::agent_exec(
                command.id,
                &command.exec_request_id,
                &generation,
            ),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        session.conversation.push(
            ChatMessage::text(
                "answer",
                desk_diagnose_core::chat::ChatRole::Assistant,
                "done",
            )
            .with_turn_id(session.current_turn_id.clone().unwrap()),
        );
        session.finish_turn(
            TurnState::Idle,
            desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        );
        rewrite_session(&db, &session).await;
        assert!(stored_session(&db).await.scheduled_request.is_some());
        exec.finalize(
            "host",
            &generation,
            &desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
                outcome: desk_agent_protocol::AgentOutcome::Err(desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::Internal,
                    message: "late failure".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }),
            },
        )
        .await
        .unwrap();
        expire_leases(&db).await;
        if !publisher_first {
            // Settlement waits while the command is open; nothing changes.
            let before = stored_session(&db).await;
            assert!(matches!(
                store.recover_committed_continuation(1, &run_id).await,
                Err(crate::schedule_store::ScheduleStoreError::Conflict)
            ));
            assert_eq!(stored_session(&db).await, before);
        }
        {
            exec.publish_once().await.unwrap();
            let written = stored_session(&db).await;
            assert!(
                written
                    .conversation
                    .iter()
                    .any(|message| message.message_id == command.event_id)
            );
            assert!(written.pending_auto_triggers.is_empty());
        }
        let settled = store
            .recover_committed_continuation(1, &run_id)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            settled.status, "running",
            "publisher first: {publisher_first}"
        );
        let projected = stored_session(&db).await;
        assert_eq!(
            projected
                .conversation
                .iter()
                .filter(|message| message.message_id == command.event_id)
                .count(),
            1
        );
        assert!(projected.pending_auto_triggers.is_empty());
        assert_eq!(projected.execution_state, ExecutionState::None);
        exec.publish_once().await.unwrap();
        assert_eq!(
            stored_session(&db).await.conversation,
            projected.conversation
        );
    }
}

/// A failed turn closes its dangling calls from the same durable records as
/// lapsed recovery: a dispatched command keeps its stored result under its
/// original receipt, any other call never ran, and a call still waiting for
/// approval stays open.
#[tokio::test]
async fn a_failed_turn_closes_dangling_calls_from_durable_records() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(&dir.path().join("failed.db")).await;
    let (_, _, generation) = fixture_for(db.clone(), false).await;
    let exec = SignalAgentExecStore::new(db.clone());
    exec.finalize(
        "host",
        &generation,
        &desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
            outcome: desk_agent_protocol::AgentOutcome::Err(desk_agent_protocol::AgentError {
                kind: desk_agent_protocol::AgentErrorKind::Internal,
                message: "command output".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        },
    )
    .await
    .unwrap();
    let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
    let (output, receipt) = exec.command_result(&command).await.unwrap().unwrap();
    let mut session = stored_session(&db).await;
    let proposal = session
        .conversation
        .iter_mut()
        .find(|message| !message.tool_calls.is_empty())
        .unwrap();
    for id in ["never-ran", "waiting"] {
        proposal.tool_calls.push(ToolCallRef {
            id: id.into(),
            name: desk_diagnose_core::command_confirmation::COMMAND_TOOL.into(),
            arguments_json: "{}".into(),
        });
    }
    session.pause_for_permission(desk_diagnose_core::session::AwaitingPermission {
        tool_call_id: "waiting".into(),
        request_id: "request-1".into(),
        ..Default::default()
    });
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    sessions
        .recover_failed_turn(
            &mut session,
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap();
    let result = |id: &str| {
        session
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some(id))
            .collect::<Vec<_>>()
    };
    let [dispatched] = result(&command.tool_call_id).try_into().unwrap();
    assert_eq!(dispatched.text, output.content);
    assert!(dispatched.text.contains("command output"));
    assert_eq!(dispatched.data_envelope.as_ref(), Some(&receipt.envelope));
    assert!(result("never-ran")[0].text.contains("not executed"));
    assert!(result("waiting").is_empty());
    assert!(session.awaiting_permission.is_some());
    assert!(session.execution_state.tasks().is_empty());
}

/// A child's recovered command result keeps a trigger for its interpreter only
/// while automatic follow-up is on; off, the result is only written.
#[tokio::test]
async fn a_recovered_child_command_result_follows_the_automatic_follow_up_switch() {
    for enabled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = file_db(&dir.path().join("child.db")).await;
        let (_store, _run_id, generation) = fixture(db.clone()).await;
        if !enabled {
            crate::automation_policy::set_auto_trigger_for_test(&db, false).await;
        }
        let exec = SignalAgentExecStore::new(db.clone());
        exec.finalize(
            "host",
            &generation,
            &desk_agent_protocol::edge_exec::EdgeExecDisposition::Executed {
                outcome: desk_agent_protocol::AgentOutcome::Err(desk_agent_protocol::AgentError {
                    kind: desk_agent_protocol::AgentErrorKind::Internal,
                    message: "child command failed".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }),
            },
        )
        .await
        .unwrap();
        // The transaction-local projection a child's recovery runs.
        let mut recovered = stored_session(&db).await;
        recovered.agent_role = desk_diagnose_core::subagent::AgentRole::subagent_for_test("root");
        let txn = sea_orm::TransactionTrait::begin(&db).await.unwrap();
        crate::capability_grant_store::scheduled_recovery::reconcile_on(
            &txn,
            &mut recovered,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let command = exec.find_by_generation(&generation).await.unwrap().unwrap();
        assert!(
            recovered
                .conversation
                .iter()
                .any(|message| message.message_id == command.event_id),
            "enabled: {enabled}"
        );
        let triggers: Vec<_> = recovered
            .pending_auto_triggers
            .iter()
            .map(|pending| pending.event_id.as_str())
            .collect();
        if enabled {
            assert_eq!(triggers, [command.event_id.as_str()]);
        } else {
            assert!(triggers.is_empty(), "{triggers:?}");
        }
    }
}
