//! Actual OSS entry, SQLite and synthetic HTTP model; no device UI is exercised.

use super::*;
use crate::agent_run_event_store::{InputSubject, SignalAgentRunEventStore};
use desk_agent_protocol::ai_agent::AiAgentObjectContextOperation;
use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

pub(super) async fn capture_request_with_tool_or_describe<F>(
    listener: &tokio::net::TcpListener,
    tool_name: &str,
    mut make_reply: F,
) -> Vec<u8>
where
    F: FnMut(&serde_json::Value) -> String,
{
    let mut loaded = false;
    let first = capture_one_openai_request_with_reply(listener, |body| {
        let request: serde_json::Value = serde_json::from_slice(body).unwrap();
        if request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == tool_name)
        {
            loaded = true;
            make_reply(&request)
        } else {
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "describe_tools"),
                "{tool_name} not loaded and describe_tools missing: {request}"
            );
            super::permission_object::tool_reply_with_id(
                &format!("call-describe-{tool_name}"),
                "describe_tools",
                serde_json::json!({"tool_names": [tool_name]}),
            )
        }
    })
    .await;
    if !loaded {
        capture_one_openai_request_with_reply(listener, |body| {
            let request: serde_json::Value = serde_json::from_slice(body).unwrap();
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == tool_name),
                "{tool_name} still missing after describe_tools: {request}"
            );
            make_reply(&request)
        })
        .await
    } else {
        first
    }
}

#[actix_web::test]
async fn targetless_owner_turn_uses_audited_provider_and_keeps_its_answer() {
    personal_input_roundtrip(Vec::new(), false).await;
}

#[actix_web::test]
async fn personal_input_with_selected_targets_runs_under_the_same_account() {
    personal_input_roundtrip(vec!["selected-mac".into(), "selected-linux".into()], false).await;
}

#[actix_web::test]
async fn selectable_temporary_owner_turn_keeps_its_mode_across_followups() {
    personal_input_roundtrip(vec!["selected-mac".into(), "selected-linux".into()], true).await;
}

#[actix_web::test]
async fn queued_owner_input_runs_after_reopen_without_the_submitting_connection() {
    desk_diagnose_core::future::boxed(|| queued_owner_input_roundtrip(false, false, false)).await;
}

#[actix_web::test]
async fn workbench_queue_scans_into_independent_native_conversations() {
    desk_diagnose_core::future::boxed(|| queued_owner_input_roundtrip(true, false, false)).await;
}

#[actix_web::test]
async fn deleting_workbench_closes_native_work_and_preserves_dispatched_actions() {
    desk_diagnose_core::future::boxed(|| queued_owner_input_roundtrip(true, true, false)).await;
}

#[actix_web::test]
async fn workbench_batch_reads_selected_issues_before_dispatch() {
    desk_diagnose_core::future::boxed(|| queued_owner_input_roundtrip(true, false, true)).await;
}

async fn queued_owner_input_roundtrip(workbench: bool, delete_workbench: bool, with_issues: bool) {
    use sea_orm::{ColumnTrait, QueryFilter};
    crate::ai_agent_gate::enable_test_host();
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("queued.db").display()
    );
    let connect = || crate::config::test_support::Database::connect(&url);
    let db = connect().await.unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let issue_fixture = if with_issues {
        Some(desk_signal_facade::mcp_client::test_support::IssueFixture::start().await)
    } else {
        None
    };
    let issue_binding = if let Some(fixture) = &issue_fixture {
        crate::issue_connections::update(&db, &fixture.update("1"))
            .await
            .unwrap();
        Some(
            crate::issue_connections::select_issues(&db, "1", &[fixture.selection()])
                .await
                .unwrap()[0]
                .clone(),
        )
    } else {
        None
    };
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("queue-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let ask = AiAgentAsk {
        question: "Resume the queued work".into(),
        client_message_id: "durable-queued-message".into(),
        conversation_id: Some("durable-queued-conversation".into()),
        client_timezone: "UTC".into(),
        ..Default::default()
    };
    if workbench {
        use desk_diagnose_core::session::{AgentSessionSurface, PersistedAgentSession};
        use sea_orm::{ActiveModelTrait, Set};
        let actor = owner.to_string();
        let continuation = ask.conversation_id.as_deref().unwrap();
        let root =
            derive_agent_conversation_key(&actor, AgentConversationScope::Personal, continuation);
        let now = desk_agent_data_store::datetime::utc_now();
        let mut session = PersistedAgentSession::new_workbench_coordinator(
            &actor,
            &root,
            None,
            PERSONAL_AGENT_POLICY_REVISION,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            &now.to_rfc3339(),
        )
        .unwrap();
        session.adopt_client_metadata(Some(continuation), AgentSessionSurface::AiAgent);
        crate::entity::agent_session::ActiveModel {
            conversation_id: Set(root),
            actor_id: Set(actor),
            device_id: Set(String::new()),
            state_json: Set(session.encode_json_for_storage().unwrap()),
            conversation_schema_version: Set(Some(i32::from(
                desk_diagnose_core::session::CONVERSATION_SCHEMA_VERSION,
            ))),
            version: Set(session.version),
            lease_token: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
    }
    submit_owner_turn(
        web::Data::new(SharedConnectionMap::new_oss()),
        db.clone(),
        "submission-frame".into(),
        "closed-browser".into(),
        String::new(),
        owner,
        String::new(),
        ask.clone(),
        Vec::new(),
    )
    .await;
    if !workbench {
        use futures_util::FutureExt;
        assert!(main_requests::wait_for_scan().now_or_never().is_some());
    }
    assert_eq!(
        crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .is_some(),
        workbench,
    );
    let [row]: [_; 1] = main_request::recovery_heads(&db, 0, 2)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(row.client_message_id, ask.client_message_id);
    drop(db);

    let db = connect().await.unwrap();
    let gate = std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
        desk_agent_protocol::ai_agent::AiAgentSettings {
            revision: 1,
            enabled: true,
        },
    ));
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let mut peers = Vec::new();
    if workbench {
        use desk_signal_facade::model::os::OperationSystemEnum;
        for (id, platform) in [
            ("queue-selected-mac", OperationSystemEnum::Mac),
            ("queue-unselected-linux", OperationSystemEnum::Linux),
        ] {
            crate::device_code_store::get_or_create(&db, id)
                .await
                .unwrap();
            peers.push(register_request_device(&connections, id, id, platform).await);
        }
        desk_agent_data_store::device_roster::replace(
            &db,
            &row.actor_id,
            &row.conversation_id,
            0,
            vec!["queue-selected-mac".into(), "queue-unselected-linux".into()],
        )
        .await
        .unwrap();
    }
    let executor = main_requests::SignalMainRequestExecutor::new(db.clone(), connections, gate);
    let answer_gateway = listener.clone();
    let answer = actix_web::rt::spawn(async move {
        let sse = memory_sse(serde_json::json!({"content":"Resumed by the host"}), "stop");
        if workbench {
            let spawn = report_test_call(
                "spawn-workbench-subagent",
                "create_subagent",
                serde_json::json!({
                    "name":"diagnose",
                    "instructions":"Investigate the original work"
                }),
            );
            let first = capture_one_openai_request_with_sse(
                answer_gateway.as_ref(),
                &memory_sse(serde_json::json!({"tool_calls":[spawn]}), "tool_calls"),
            )
            .await;
            let (_, title) = capture_openai_answer_with_title(answer_gateway.as_ref(), &sse).await;
            (first, title)
        } else {
            capture_openai_answer_with_title(answer_gateway.as_ref(), &sse).await
        }
    });
    tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
        .await
        .unwrap()
        .unwrap();
    let (body, _) = tokio::time::timeout(MODEL_IO_TIMEOUT, answer)
        .await
        .unwrap()
        .unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(&ask.question));
    assert_eq!(body.contains("WORKBENCH COORDINATION"), workbench);
    let execution = |request_id: &str| {
        if workbench {
            desk_diagnose_core::native_ids::workbench_work_conversation(
                &row.actor_id,
                &row.conversation_id,
                request_id,
            )
        } else {
            row.conversation_id.clone()
        }
    };
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&execution(&row.request_id), &row.actor_id, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.input_revision, 1);
    assert_eq!(
        latest_committed_answer(&snapshot).as_deref(),
        Some("Resumed by the host")
    );
    assert!(
        main_request::recovery_heads(&db, 0, 2)
            .await
            .unwrap()
            .is_empty()
    );
    let native_state = || async {
        let row = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&row.conversation_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        desk_diagnose_core::session::PersistedAgentSession::decode_boxed_json(&row.state_json)
            .unwrap()
    };
    let before = native_state().await;
    let mut pending_inputs = vec![
        ("queued-b", "Coordinate request B"),
        ("queued-c", "Coordinate request C"),
    ];
    if workbench {
        pending_inputs.push(("queued-d", "Coordinate request D"));
    }
    for (id, question) in pending_inputs {
        submit_owner_turn(
            web::Data::new(SharedConnectionMap::new_oss()),
            db.clone(),
            id.to_owned(),
            "closed-browser".into(),
            String::new(),
            owner,
            String::new(),
            AiAgentAsk {
                target_refs: if workbench && id == "queued-b" {
                    vec!["queue-selected-mac".into()]
                } else {
                    vec![]
                },
                selected_issues: issue_fixture
                    .iter()
                    .filter(|_| id == "queued-b")
                    .map(|fixture| fixture.selection())
                    .collect(),
                question: question.into(),
                client_message_id: id.into(),
                ..ask.clone()
            },
            Vec::new(),
        )
        .await;
    }
    let b = main_request::first_pending(&db, &row.actor_id, &row.conversation_id)
        .await
        .unwrap()
        .unwrap();
    let c = crate::entity::agent_main_request::Entity::find()
        .filter(crate::entity::agent_main_request::Column::ClientMessageId.eq("queued-c"))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let d = if workbench {
        Some(
            crate::entity::agent_main_request::Entity::find()
                .filter(crate::entity::agent_main_request::Column::ClientMessageId.eq("queued-d"))
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
        )
    } else {
        None
    };
    let pending_delivery = if let Some(fixture) = &issue_fixture {
        let destination = desk_agent_data_store::main_request::FrozenRequestInput::decode(&b)
            .unwrap()
            .destination;
        let (admitted, artifact) = fixture
            .publication_for(&row.actor_id, &row.conversation_id, destination)
            .await;
        desk_agent_data_store::issue_authority::put(&db, admitted.subscription.clone(), 0, 0)
            .await
            .unwrap();
        desk_agent_data_store::issue_authority::admit(&db, &admitted)
            .await
            .unwrap();
        let saved = desk_agent_data_store::issue_reply::freeze(
            &db,
            &artifact,
            desk_agent_data_store::issue_reply::DeliveryMode::Automatic,
            jiff::Timestamp::now().as_millisecond(),
        )
        .await
        .unwrap();
        fixture.enable_replies(false);
        fixture.pause_next_reply();
        let delivery_db = db.clone();
        let delivery = actix_web::rt::spawn(async move {
            crate::issue_replies::deliver_next(&delivery_db, "node-delivery", "pending-a").await
        });
        fixture.wait_for_read().await;
        assert_eq!(fixture.writes(), 1);
        Some((saved, delivery))
    } else {
        None
    };
    assert_changed_batch_charges_nothing(&db, &executor, &[&b, &c]).await;
    let mut decisions = vec![
        serde_json::json!({"request_id":b.request_id,"route":"native"}),
        if workbench {
            serde_json::json!({"request_id":c.request_id,"route":"worker","dispatch":{}})
        } else {
            serde_json::json!({"request_id":c.request_id,"route":"native"})
        },
    ];
    if let Some(d) = &d {
        decisions.push(serde_json::json!({"request_id":d.request_id,"route":"native"}));
    }
    let pending_request_id = b.request_id.clone();
    let reply = serde_json::json!({"decisions":decisions}).to_string();
    let batch = actix_web::rt::spawn({
        let listener = listener.clone();
        async move {
            let decision = memory_sse(serde_json::json!({"content":reply}), "stop");
            if !workbench {
                return capture_one_openai_request_with_sse(listener.as_ref(), &decision).await;
            }
            let pending = report_test_call(
                "read-pending-devices",
                "read_coordination_request",
                serde_json::json!({"request_id":pending_request_id}),
            );
            let mut foreign_request = report_test_call(
                "read-foreign-request",
                "read_coordination_request",
                serde_json::json!({"request_id":"unleased-owner-request"}),
            );
            foreign_request["index"] = 1.into();
            let mut calls = vec![pending, foreign_request];
            if let Some(issue) = &issue_binding {
                let mut read = report_test_call(
                    "batch-issue-read",
                    "call_external_tool",
                    serde_json::json!({"request_id":pending_request_id,"tool_ref":issue.tool_ref(),"args":{"method":"get"}}),
                );
                read["index"] = 2.into();
                let mut forged = report_test_call(
                    "batch-forged-issue-write",
                    "call_external_tool",
                    serde_json::json!({"request_id":pending_request_id,"tool_ref":issue.tool_ref(),"args":{"method":"add_comment"}}),
                );
                forged["index"] = 3.into();
                calls.extend([read, forged]);
            }
            let original = capture_one_openai_request_with_sse(
                listener.as_ref(),
                &memory_sse(serde_json::json!({"tool_calls":calls}), "tool_calls"),
            )
            .await;
            let decided = capture_one_openai_request_with_sse(listener.as_ref(), &decision).await;
            let sent: serde_json::Value = serde_json::from_slice(&decided).unwrap();
            assert!(sent["tools"].as_array().is_none_or(Vec::is_empty));
            let results: Vec<_> = sent["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "tool")
                .map(|message| {
                    let result: serde_json::Value =
                        serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
                    result
                })
                .collect();
            assert_eq!(results.len(), if issue_binding.is_some() { 4 } else { 2 });
            assert_eq!(results[0]["request_id"], pending_request_id);
            assert_eq!(results[0]["devices"].as_array().unwrap().len(), 1);
            assert_eq!(results[0]["devices"][0]["target_ref"], "queue-selected-mac");
            assert_eq!(results[0]["devices"][0]["platform"], "macOS");
            assert_eq!(results[0]["devices"][0]["online"], true);
            assert_eq!(results[1], serde_json::json!({"status":"unavailable"}));
            if issue_binding.is_some() {
                assert!(
                    results[2]
                        .to_string()
                        .contains("Reproduce the macOS problem")
                );
                assert_eq!(results[3], results[1]);
            }
            original
        }
    });
    tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
        .await
        .unwrap()
        .unwrap();
    let captured = tokio::time::timeout(MODEL_IO_TIMEOUT, batch)
        .await
        .unwrap()
        .unwrap();
    if let Some((saved, delivery)) = pending_delivery {
        let live = desk_agent_data_store::issue_reply::load(&db, &row.actor_id, &saved.artifact_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(live.state, desk_agent_data_store::issue_reply::DISPATCHED);
        for pending in [&b, &c] {
            let routed = desk_agent_data_store::main_request::load(
                &db,
                &row.actor_id,
                &row.conversation_id,
                &pending.request_id,
            )
            .await
            .unwrap()
            .unwrap();
            assert!(routed.coordinated || routed.first_dispatch_json.is_some());
        }
        let before_release = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&row.conversation_id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        issue_fixture.as_ref().unwrap().release_read();
        assert!(delivery.await.unwrap().unwrap());
        let completed =
            desk_agent_data_store::issue_reply::load(&db, &row.actor_id, &saved.artifact_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            completed.state,
            desk_agent_data_store::issue_reply::DELIVERED
        );
        assert_eq!(
            crate::entity::agent_session::Entity::find_by_id(before_release.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            before_release
        );
    }
    let batch_body: serde_json::Value = serde_json::from_slice(&captured).unwrap();
    let projected = batch_body["messages"].to_string();
    assert!(projected.contains("Coordinate request B"));
    assert!(projected.contains("Coordinate request C"));
    assert!(!projected.contains(&ask.question));
    if workbench {
        let tools = batch_body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), if with_issues { 3 } else { 2 });
        assert_eq!(tools[0]["function"]["name"], "read_coordination_request");
        assert_eq!(tools[1]["function"]["name"], "load_skill");
        if with_issues {
            assert_eq!(tools[2]["function"]["name"], "call_external_tool");
        }
    } else {
        assert!(batch_body["tools"].as_array().is_none_or(Vec::is_empty));
    }
    let decided = native_state().await;
    assert_eq!(decided.input_revision, before.input_revision);
    assert_eq!(decided.focus_epoch, before.focus_epoch);
    assert_eq!(decided.conversation, before.conversation);
    assert!(decided.main_coordination.is_none());
    for pending in [&b, &c] {
        let saved = main_request::load(
            &db,
            &row.actor_id,
            &row.conversation_id,
            &pending.request_id,
        )
        .await
        .unwrap()
        .unwrap();
        if workbench && pending.id == c.id {
            assert!(!saved.coordinated);
            assert!(saved.first_dispatch_json.is_some());
            assert!(saved.first_worker_request_id.is_none());
        } else {
            assert!(saved.coordinated);
        }
    }
    let activate_without_claim = |row: crate::entity::agent_main_request::Model| {
        let db = &db;
        let execution = execution(&row.request_id);
        async move {
            let frozen = main_request::FrozenRequestInput::decode(&row).unwrap();
            let providers = ai_agent_provider_registry();
            let scope = AgentScope {
                granted: frozen
                    .reads
                    .tool_names
                    .iter()
                    .map(|name| {
                        providers
                            .capability_for_tool(name)
                            .unwrap()
                            .required_capability
                    })
                    .collect(),
                expires_at: frozen.reads.expires_at.clone(),
                policy_name: None,
            };
            let message = desk_diagnose_core::model_message_labels::model_bound_user_message(
                frozen.ask.client_message_id.clone(),
                frozen.ask.question.clone(),
                frozen.destination,
            )
            .unwrap();
            let input = crate::agent_run_event_store::AppendUserFollowupParams {
                client_timezone: frozen.ask.client_timezone,
                temporary_conversation: None,
                event_id: frozen.ask.client_message_id,
                run_id: execution,
                client_conversation_id: frozen.ask.conversation_id,
                actor_id: row.actor_id,
                device_id: String::new(),
                target_refs: frozen.ask.target_refs,
                surface: AgentSessionSurface::AiAgent,
                policy_revision: PERSONAL_AGENT_POLICY_REVISION,
                current_scope: scope,
                read_context: Some(frozen.reads),
                message,
                created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                entered_secret_refs: Vec::new(),
                upload_ids: Vec::new(),
                explicit_skills: Vec::new(),
                device_upload_inputs: Vec::new(),
                verified_device_uploads: Vec::new(),
            };
            SignalAgentRunEventStore::new(db.clone())
                .admit_user_input(
                    &input,
                    None,
                    OwnerAdmission::Activate {
                        issue_source: None,
                        request_id: &row.request_id,
                    },
                )
                .await
                .unwrap()
        }
    };
    if workbench {
        let ack = activate_without_claim(
            main_request::first_pending(&db, &row.actor_id, &row.conversation_id)
                .await
                .unwrap()
                .unwrap(),
        )
        .await
        .native()
        .unwrap();
        assert!(ack.newly_appended);
    }
    let next_gateway = listener.clone();
    let gateway = actix_web::rt::spawn(async move {
        let listener = next_gateway;
        let reply = memory_sse(serde_json::json!({"content":"Request B handled"}), "stop");
        // A new work conversation is also given a title.
        if workbench {
            capture_openai_answer_with_title(listener.as_ref(), &reply)
                .await
                .0
        } else {
            capture_one_openai_request_with_sse(listener.as_ref(), &reply).await
        }
    });
    tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
        .await
        .unwrap()
        .unwrap();
    let native = tokio::time::timeout(MODEL_IO_TIMEOUT, gateway)
        .await
        .unwrap()
        .unwrap();
    let native = String::from_utf8(native).unwrap();
    assert!(native.contains("Coordinate request B"));
    assert!(!native.contains("Coordinate request C"));
    assert_eq!(
        native_state().await.input_revision,
        if workbench { 0 } else { 2 }
    );
    assert_eq!(
        main_request::recovery_heads(&db, 0, 2).await.unwrap()[0].request_id,
        c.request_id
    );
    if workbench {
        let second = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .read_snapshot_for_subject(&execution(&b.request_id), &row.actor_id, "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.input_revision, 1);
        assert_eq!(
            latest_committed_answer(&second).as_deref(),
            Some("Request B handled")
        );
        assert_eq!(
            native_state().await.coordinating_work.as_deref(),
            Some(b.request_id.as_str())
        );
    }
    let c_work = execution(&c.request_id);
    let destination_change = if let Some(d) = d {
        tokio::time::timeout(MODEL_IO_TIMEOUT, executor.scan_once(0))
            .await
            .unwrap()
            .unwrap();
        let committed = main_request::load(&db, &row.actor_id, &row.conversation_id, &c.request_id)
            .await
            .unwrap()
            .unwrap();
        assert!(committed.coordinated && committed.pending_input_json.is_none());
        assert!(committed.first_dispatch_json.is_none());
        assert!(matches!(
            activate_without_claim(c.clone()).await,
            OwnerAdmissionResult::Dispatched
        ));
        let work = execution(&c.request_id);
        // The work's own subagent has the original request as its first task.
        let [child]: [_; 1] = crate::entity::agent_subagent::Entity::find()
            .filter(crate::entity::agent_subagent::Column::RootConversationId.eq(&work))
            .all(&db)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        let [task]: [_; 1] = crate::entity::agent_subagent_task::Entity::find()
            .filter(crate::entity::agent_subagent_task::Column::SubagentId.eq(&child.subagent_id))
            .all(&db)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            committed.first_worker_request_id.as_deref(),
            Some(task.task_id.as_str())
        );
        assert_eq!(task.state, "todo");
        assert!(task.details.contains("Coordinate request C"));
        assert!(!task.details.contains("Coordinate request B"));
        let pending = desk_agent_data_store::subagent_store::pending_on(
            &db,
            desk_diagnose_core::subagent::mailbox::MailboxDirection::ToSubAgent,
            &child.subagent_id,
            8,
        )
        .await
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, "task_assigned");
        let ack = activate_without_claim(d.clone()).await.native().unwrap();
        assert!(ack.newly_appended);
        d
    } else {
        c
    };
    if workbench {
        use crate::{agent_subagent_store::SubAgentStore, entity::agent_subagent as subagent};
        use desk_agent_protocol::ai_agent::subagent::{AiAgentStopControl, SubAgentStopChoice};
        let child = subagent::Entity::find()
            .filter(subagent::Column::RootConversationId.eq(&c_work))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let child_task = |db: DatabaseConnection, id: String| async move {
            crate::entity::agent_subagent_task::Entity::find()
                .filter(crate::entity::agent_subagent_task::Column::SubagentId.eq(id))
                .one(&db)
                .await
                .unwrap()
                .unwrap()
        };
        let store = SubAgentStore::new(db.clone());
        if delete_workbench {
            let native_works = [
                execution(&row.request_id),
                execution(&b.request_id),
                c_work,
                execution(&destination_change.request_id),
            ];
            desk_diagnose_core::future::boxed(|| {
                verify_workbench_deletion(
                    &db,
                    &row,
                    &child,
                    &native_works,
                    &destination_change.request_id,
                )
            })
            .await;
            executor.scan_once(0).await.unwrap();
            return;
        }
        let mut control = AiAgentStopControl {
            client_request_id: "workbench-stop-main".into(),
            expected_input_revision: 0,
            expected_control_revision: native_state().await.control_revision,
            subagent_choice: None,
        };
        assert!(
            store
                .stop_for_owner(&row.conversation_id, &row.actor_id, "", &control)
                .await
                .is_err()
        );
        control.subagent_choice = Some(SubAgentStopChoice::MainOnly);
        let stopped = store
            .stop_for_owner(&row.conversation_id, &row.actor_id, "", &control)
            .await
            .unwrap();
        assert!(stopped.result.stopped_subagents.is_empty());
        assert_eq!(
            child_task(db.clone(), child.subagent_id.clone())
                .await
                .state,
            "todo"
        );
        assert_eq!(
            store
                .stop_for_owner(&row.conversation_id, &row.actor_id, "", &control)
                .await
                .unwrap(),
            stopped
        );
        let before = main_request::load(
            &db,
            &row.actor_id,
            &row.conversation_id,
            &destination_change.request_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(before.pending_input_json.is_some());
        executor.scan_once(0).await.unwrap();
        assert_eq!(
            main_request::load(
                &db,
                &row.actor_id,
                &row.conversation_id,
                &destination_change.request_id
            )
            .await
            .unwrap()
            .unwrap(),
            before
        );
        let all = store
            .stop_for_owner(
                &row.conversation_id,
                &row.actor_id,
                "",
                &AiAgentStopControl {
                    client_request_id: "workbench-stop-workers".into(),
                    expected_input_revision: 0,
                    expected_control_revision: stopped.result.control_revision,
                    subagent_choice: Some(SubAgentStopChoice::IncludeSubAgents),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            all.result.stopped_subagents,
            vec![child.subagent_id.clone()]
        );
        // Its task is cancelled and its unread input voided, so it has no
        // turn to start.
        assert_eq!(
            child_task(db.clone(), child.subagent_id.clone())
                .await
                .state,
            "cancelled"
        );
        assert!(
            desk_agent_data_store::subagent_store::pending_on(
                &db,
                desk_diagnose_core::subagent::mailbox::MailboxDirection::ToSubAgent,
                &child.subagent_id,
                8,
            )
            .await
            .unwrap()
            .is_empty()
        );
        store
            .resume_main_queue_for_owner(
                &row.conversation_id,
                &row.actor_id,
                "",
                all.result.control_revision,
            )
            .await
            .unwrap();
    }
    let mut changed_model = crate::model_provider::load(&db).await.unwrap();
    changed_model.model = Some("different-destination".into());
    crate::model_provider::save(&db, changed_model)
        .await
        .unwrap();
    executor.scan_once(0).await.unwrap();
    let receipt = main_request::receipts(
        &db,
        &row.actor_id,
        &row.conversation_id,
        Some(&destination_change.request_id),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    // The queued input follows the owner's new model of the gateway family
    // instead of failing.
    assert_ne!(
        receipt.state,
        desk_agent_protocol::ai_agent::MainRequestState::Failed
    );
    assert_eq!(receipt.failure, None);
    assert_eq!(
        native_state().await.input_revision,
        if workbench { 0 } else { 2 }
    );
    if let Some(fixture) = issue_fixture {
        assert_eq!(fixture.writes(), 1);
        fixture.stop().await;
    }
}

async fn verify_workbench_deletion(
    db: &DatabaseConnection,
    root: &desk_agent_data_store::entity::agent_main_request::Model,
    worker: &crate::entity::agent_subagent::Model,
    native_works: &[String],
    unclaimed_request: &str,
) {
    use crate::agent_session_store::SignalAgentSessionStore;
    use crate::agent_subagent_store::{assert_stop_only, reclaim_condition, seed_native_stop_test};
    use crate::entity::{
        agent_delegation_group as group, agent_exec_task as command,
        agent_file_recovery_cleanup as removed, agent_session as session,
        agent_subagent as subagent, agent_subagent_task as task,
    };
    use sea_orm::{ColumnTrait, QueryFilter};
    let now = desk_agent_data_store::datetime::utc_now();
    let action =
        seed_native_stop_test(db, &worker.child_conversation_id, "workbench-original").await;
    let [head]: [_; 1] = desk_agent_data_store::main_request::recovery_heads(db, 0, 8)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(head.conversation_id, root.conversation_id);
    assert_eq!(head.request_id, unclaimed_request);
    assert!(head.input_revision.is_some() && head.pending_input_json.is_some());
    assert!(
        session::Entity::find()
            .filter(session::Column::ConversationId.eq(&root.conversation_id))
            .filter(reclaim_condition(now.timestamp_millis()))
            .one(db)
            .await
            .unwrap()
            .is_none(),
        "live native work holds the coordinator even without the queue filter"
    );

    let session_store = SignalAgentSessionStore::new(db.clone());
    assert!(
        session_store
            .delete_for_subject(&root.conversation_id, "2", "")
            .await
            .is_err()
    );
    session_store
        .delete_for_subject(&root.conversation_id, &root.actor_id, "")
        .await
        .unwrap();
    assert!(
        desk_agent_data_store::main_request::receipts(
            db,
            &root.actor_id,
            &root.conversation_id,
            None
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        desk_agent_data_store::device_roster::load(db, &root.actor_id, &root.conversation_id)
            .await
            .unwrap()
            .is_none()
    );
    for conversation in std::iter::once(&root.conversation_id).chain(native_works.iter()) {
        assert!(
            session::Entity::find()
                .filter(session::Column::ConversationId.eq(conversation))
                .one(db)
                .await
                .unwrap()
                .is_none()
        );
        let marker = removed::Entity::find_by_id(conversation)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(marker.history_deleted_at_unix_ms.is_some());
    }
    let work_group = group::Entity::find()
        .filter(group::Column::RootConversationId.eq(&worker.root_conversation_id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(work_group.source_admission, "closed");
    let deleted = subagent::Entity::find_by_id(worker.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert!(deleted.deleted_at_ms.is_some());
    assert!(
        task::Entity::find()
            .filter(task::Column::SubagentId.eq(&worker.subagent_id))
            .all(db)
            .await
            .unwrap()
            .iter()
            .all(|task| task.state == "cancelled")
    );
    let settled = command::Entity::find_by_id(action.id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_stop_only(&action, &settled);
    let child_removal = removed::Entity::find_by_id(&worker.child_conversation_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_removal.actor_id, root.actor_id);
}

fn report_test_call(id: &str, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"index":0,"id":id,"type":"function","function":{
        "name":name,"arguments":arguments.to_string()
    }})
}

async fn assert_changed_batch_charges_nothing(
    db: &DatabaseConnection,
    executor: &main_requests::SignalMainRequestExecutor,
    requests: &[&crate::entity::agent_main_request::Model],
) {
    use sea_orm::ConnectionTrait;
    db.execute_unprepared(&format!(
        "CREATE TRIGGER changed_batch AFTER UPDATE OF coordination_attempts ON \
         agent_main_request WHEN NEW.id = {} BEGIN UPDATE agent_main_request SET \
         activation_attempts = activation_attempts + 1 WHERE id = {}; END",
        requests[0].id, requests[1].id
    ))
    .await
    .unwrap();
    tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
        .await
        .unwrap()
        .unwrap();
    db.execute_unprepared("DROP TRIGGER changed_batch")
        .await
        .unwrap();
    for row in requests {
        let saved = main_request::load(db, &row.actor_id, &row.conversation_id, &row.request_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.state, main_request::QUEUED);
        assert_eq!(saved.coordination_attempts, row.coordination_attempts);
        assert_eq!(saved.activation_attempts, 0);
        assert!(saved.activation_retry_at_ms.is_none());
    }
}

async fn personal_input_roundtrip(target_refs: Vec<String>, temporary: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    for reference in &target_refs {
        crate::device_code_store::get_or_create(&db, reference)
            .await
            .unwrap();
    }
    if !target_refs.is_empty() {
        use desk_signal_facade::model::os::OperationSystemEnum;
        for (id, name, platform) in [
            ("selected-mac", "Mac for testing", OperationSystemEnum::Mac),
            (
                "selected-linux",
                "Linux for regression",
                OperationSystemEnum::Linux,
            ),
            (
                "unselected-windows",
                "Other device",
                OperationSystemEnum::Windows,
            ),
        ] {
            register_request_device(&connections, id, name, platform).await;
        }
    }
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("targetless-fixture".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let gateway = actix_web::rt::spawn(async move {
        let first_answer = memory_sse(
            serde_json::json!({"content":"first targetless answer"}),
            "stop",
        );
        let (first, _) = capture_openai_answer_with_title(&listener, &first_answer).await;
        let second = capture_one_openai_request_with_reply(&listener, |_| {
            memory_sse(
                serde_json::json!({"content":"second targetless answer"}),
                "stop",
            )
        })
        .await;
        [first, second]
    });
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let ask = AiAgentAsk {
        temporary_conversation: Some(temporary),
        target_refs: target_refs.clone(),
        question: "Help me draft a test case".into(),
        client_message_id: "targetless-owner-input".into(),
        conversation_id: Some("targetless-owner-conversation".into()),
        client_timezone: "UTC".into(),
        ..Default::default()
    };
    let followup = AiAgentAsk {
        question: "Now give me the expected result".into(),
        client_message_id: "targetless-owner-followup".into(),
        ..ask.clone()
    };
    for (index, input) in [ask.clone(), followup.clone(), followup]
        .into_iter()
        .enumerate()
    {
        tokio::time::timeout(
            SCENARIO_TIMEOUT,
            run_turn(
                connections.clone(),
                db.clone(),
                format!("targetless-owner-request-{index}"),
                "owner-browser".into(),
                String::new(),
                owner,
                String::new(),
                input,
            ),
        )
        .await
        .unwrap();
    }
    let [first, second] = tokio::time::timeout(MODEL_IO_TIMEOUT, gateway)
        .await
        .unwrap()
        .unwrap();
    for (wire, role, content) in [
        (first, "user", ask.question.as_str()),
        (second, "assistant", "first targetless answer"),
    ] {
        let request: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == role && message["content"] == content),
            "missing {role} message {content:?} in {:?}",
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] != "system")
                .collect::<Vec<_>>(),
        );
        assert_targetless_web_tools(&request, false);
        assert!(
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == desk_diagnose_core::owner_question::TOOL)
        );
        if !target_refs.is_empty() {
            let catalogue = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .find(|text| text.contains("\"request_devices\""))
                .expect("selected device catalogue");
            assert!(catalogue.contains("\"target_ref\":\"dev1\""));
            assert!(catalogue.contains("\"platform\":\"macOS\""));
            assert!(catalogue.contains("\"name\":\"Mac for testing\""));
            assert!(catalogue.contains("\"target_ref\":\"dev2\""));
            assert!(catalogue.contains("\"platform\":\"Linux\""));
            assert!(!catalogue.contains("selected-mac"));
            assert!(!catalogue.contains("selected-linux"));
            assert!(!catalogue.contains("unselected-windows"));
        }
    }

    let actor = owner.to_string();
    let run = derive_agent_conversation_key(
        &actor,
        AgentConversationScope::Personal,
        ask.conversation_id.as_deref().unwrap(),
    );
    let session = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        latest_committed_answer(&session).as_deref(),
        Some("second targetless answer")
    );
    assert_eq!(session.input_revision, 2);
    let stored = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let stored =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&stored.state_json)
            .unwrap();
    assert!(stored.device_id.is_empty());
    assert_eq!(stored.agent_data.as_ref().unwrap().temporary, temporary);
    assert_eq!(
        stored
            .agent_request_targets()
            .unwrap()
            .iter()
            .map(|target| target.reference.as_str())
            .collect::<Vec<_>>(),
        target_refs
    );
    let receipts = crate::entity::model_egress_receipt::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert_eq!(receipts.len(), 3);
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt.state == crate::model_egress_store::STATE_SUCCEEDED)
    );
}

pub(super) async fn register_request_device(
    connections: &SharedConnectionMap,
    id: &str,
    name: &str,
    platform: desk_signal_facade::model::os::OperationSystemEnum,
) -> actix_web::HttpResponse {
    use desk_signal_facade::model::{
        auth_context::AuthContext, connection::ConnectionModel, peer::PeerInfo,
        signal::RemoteDeskTypeEnum,
    };
    use std::sync::Arc;
    let request = actix_web::test::TestRequest::get()
        .insert_header(("upgrade", "websocket"))
        .insert_header(("connection", "upgrade"))
        .insert_header(("sec-websocket-version", "13"))
        .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .to_http_request();
    let payload = <web::Payload as actix_web::FromRequest>::from_request(
        &request,
        &mut actix_web::dev::Payload::None,
    )
    .await
    .unwrap();
    let (response, socket, _) = actix_ws::handle(&request, payload).unwrap();
    let connection_id = format!("live-{id}");
    connections.write().await.insert(
        connection_id.clone(),
        ConnectionState {
            lifecycle: Default::default(),
            model: Arc::new(ConnectionModel {
                connection_id,
                ip: None,
                version_info: None,
                peer: PeerInfo {
                    remote_desk_type: RemoteDeskTypeEnum::Server,
                    operation_system: platform,
                    display_name: Some(name.into()),
                },
                exec_capabilities: desk_signal_facade::model::peer::HostExecCapabilities {
                    available_exec_shells: vec!["bash".into()],
                    ..Default::default()
                },
                ai_agent_settings: Some(desk_agent_protocol::ai_agent::AiAgentSettings {
                    revision: 1,
                    enabled: true,
                }),
                device_id: Some(id.into()),
                owner_node_id: None,
                requester_is_owner: false,
            }),
            client_id: Some(id.into()),
            session: Arc::new(tokio::sync::RwLock::new(socket)),
            terminal_connection_ids: Default::default(),
            request_callback_map: Default::default(),
            device_code: None,
            auth_context: AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
        },
    );
    response
}

#[actix_web::test]
async fn personal_input_seals_command_only_for_the_selected_device() {
    run_selected_command(SelectedCommandFinish::Foreground).await;
}

#[actix_web::test]
async fn personal_input_seals_command_and_continues_after_background_result() {
    run_selected_command(SelectedCommandFinish::Background).await;
}

#[actix_web::test]
async fn personal_input_seals_command_but_retires_a_late_receipt_after_supersession() {
    run_selected_command(SelectedCommandFinish::Retired).await;
}

#[actix_web::test]
async fn direct_personal_command_uses_no_review_on_the_selected_device() {
    run_selected_command(SelectedCommandFinish::NoReview).await;
}

enum SelectedCommandFinish {
    Foreground,
    Background,
    Retired,
    NoReview,
}

async fn run_selected_command(finish: SelectedCommandFinish) {
    let background = matches!(
        finish,
        SelectedCommandFinish::Background | SelectedCommandFinish::Retired
    );
    let no_review = matches!(finish, SelectedCommandFinish::NoReview);
    let retired = matches!(finish, SelectedCommandFinish::Retired);
    let stream_resume = matches!(finish, SelectedCommandFinish::Foreground);
    static DEVICE_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _fixture = DEVICE_FIXTURE.lock().await;
    use crate::controller::ai_agent_session::decide_permission_on;
    use desk_agent_data_store::main_request::{OwnerAdmission, OwnerAdmissionResult};
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::controller::ai_agent_session::{
        PermissionDecisionBody, PermissionDecisionItemBody, PermissionItemDecisionBody,
    };
    use desk_signal_facade::model::os::OperationSystemEnum;
    use serde_json::{Value, json};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("selected-command-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            exec_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    if background {
        crate::ai_agent_gate::enable_test_host();
        crate::agent_runtime::register_continuation_connections(connections.clone());
    }
    let now = desk_agent_data_store::datetime::utc_now();
    let mut peers = Vec::new();
    for id in ["command-selected", "command-outside"] {
        crate::device_code_store::get_or_create(&db, id)
            .await
            .unwrap();
        peers.push(register_request_device(&connections, id, id, OperationSystemEnum::Linux).await);
        let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
        cache.remove_connection(&format!("live-{id}"));
        cache
            .update(
                &format!("live-{id}"),
                ComputerUseReadiness {
                    schema_version: COMPUTER_USE_SCHEMA_VERSION,
                    revision: 1,
                    observed_at: now.to_rfc3339(),
                    expires_at: (now
                        + desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_mins(2),
                        ))
                    .to_rfc3339(),
                    server_api_version: 1,
                    os: "linux".into(),
                    interactive_user_home: None,
                    exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                    exec_identity: desk_agent_protocol::exec::ExecIdentity {
                        elevated: false,
                        system: false,
                        root: false,
                    },
                    interactive_session_incarnation: "desktop:worker".into(),
                    local_ceiling_revision: 1,
                    unattended_command_execution: no_review,
                    capabilities: vec![ComputerUseCapabilityReadiness {
                        capability: Capability::ShellExecConfirmed,
                        adapter: ComputerUseAdapterRef {
                            kind: ComputerUseAdapterKind::Terminal,
                            version: "1".into(),
                        },
                        supported: true,
                        ready: true,
                        reason: None,
                    }],
                    context_references: vec![],
                },
                desk_agent_data_store::datetime::from_database(now).unwrap(),
            )
            .unwrap();
    }
    let intent = "selected-command-conversation";
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let browser_peer = if stream_resume {
        use desk_signal_facade::model::{auth_context::AuthContext, signal::RemoteDeskTypeEnum};
        let peer = register_request_device(
            &connections,
            "command-browser",
            "Browser",
            OperationSystemEnum::Mac,
        )
        .await;
        let mut connections = connections.write().await;
        let mut browser = connections.get("live-command-browser").unwrap().clone();
        browser.auth_context = AuthContext::cookie(owner, RemoteDeskTypeEnum::Browser);
        browser.lifecycle = Default::default();
        connections.insert("live-command-browser".into(), browser);
        Some(peer)
    } else {
        None
    };
    let actor = owner.to_string();
    let run = derive_agent_conversation_key(&actor, AgentConversationScope::Personal, intent);
    let model_db = db.clone();
    let model_run = run.clone();
    let model_actor = actor.clone();
    let model = actix_web::rt::spawn(async move {
        let reply = |target: &str| {
            memory_sse(
                // The command is called directly and pauses for its own approval.
                json!({"tool_calls":[{"index":0,"id":format!("plan-{target}"),"type":"function","function":{
                    "name":"exec_command","arguments":json!({
                    "target_ref":target,"shell":"bash","command":"df -h","timeout_ms":1000
                    }).to_string()
                }}]}),
                "tool_calls",
            )
        };
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let spec = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == "exec_command")
                .unwrap();
            assert!(spec["function"]["parameters"]["properties"]["target_ref"].is_object());
            assert!(request["messages"].to_string().contains("command-selected"));
            assert!(!request["messages"].to_string().contains("command-outside"));
            let messages = request["messages"].to_string();
            assert!(!messages.contains("edge_disconnected"));
            assert!(!messages.contains("read_process_list"));
            assert!(messages.contains("process-level CPU or disk details"));
            reply("command-outside")
        })
        .await;
        if no_review {
            use desk_agent_protocol::ai_agent::approval_mode::{
                AgentApprovalMode, UpdateAgentApprovalMode,
            };
            assert!(
                crate::agent_approval_store::save_preference(
                    &model_db,
                    &model_actor,
                    UpdateAgentApprovalMode {
                        session: model_run,
                        expected_revision: 1,
                        mode: AgentApprovalMode::NoReview,
                        no_review_confirmation_id: Some("fixture-owner-confirmation".into()),
                    },
                )
                .await
                .unwrap()
                .is_some()
            );
        }
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert!(
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["role"] == "tool"
                        && message["tool_call_id"] == "plan-command-outside"
                        && message["content"].as_str().is_some_and(
                            |value| value.contains("Selected agent device is unavailable")
                        )),
                "{request}"
            );
            reply("command-selected")
        })
        .await;
        // Once approved, the server runs the paused command itself; the model
        // is neither forced nor asked to call it again.
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            if background {
                assert!(
                    !request["messages"]
                        .to_string()
                        .contains("SELECTED_DISK_RECEIPT")
                );
                // The running command stays a task of this targetless conversation.
                let names = tool_names(&request);
                for name in ["read_task_output", "stop_task"] {
                    assert!(names.iter().any(|tool| tool == name), "{name} {names:?}");
                }
                return memory_sse(json!({"content":"Waiting for the disk report."}), "stop");
            }
            assert!(
                request["messages"]
                    .to_string()
                    .contains("SELECTED_DISK_RECEIPT"),
                "{request}"
            );
            memory_sse(json!({"content":"Received the disk report."}), "stop")
        })
        .await;
        if background && !retired {
            let task_id = crate::entity::agent_exec_task::Entity::find()
                .one(&model_db)
                .await
                .unwrap()
                .unwrap()
                .exec_request_id;
            let mut received_result = false;
            while !received_result {
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    let messages = request["messages"].to_string();
                    if messages.contains("Create a short conversation title") {
                        return memory_sse(
                            json!({"content":"{\"title\":\"Check Disk Space\"}"}),
                            "stop",
                        );
                    }
                    assert!(
                        messages.contains("SELECTED_DISK_RECEIPT"),
                        "{}",
                        request["messages"].as_array().unwrap().last().unwrap()
                    );
                    received_result = true;
                    // The finished command's output stays readable.
                    let names = tool_names(&request);
                    assert!(
                        names.iter().any(|tool| tool == "read_task_output"),
                        "{names:?}"
                    );
                    memory_sse(
                        json!({"tool_calls":[{"index":0,"id":"read-output","type":"function","function":{
                            "name":"read_task_output",
                            "arguments":json!({"background_task_id":task_id}).to_string()
                        }}]}),
                        "tool_calls",
                    )
                })
                .await;
            }
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let read = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "tool" && m["tool_call_id"] == "read-output")
                    .unwrap_or_else(|| panic!("{request}"));
                assert!(
                    read["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("SELECTED_DISK_RECEIPT")),
                    "{read}"
                );
                memory_sse(json!({"content":"Received the disk report."}), "stop")
            })
            .await;
        }
    });
    let roster = crate::controller::ai_agent_session::update_roster(
        &db,
        &crate::controller::ai_agent_session::AiAgentDeviceRosterBody {
            conversation: intent.into(),
            expected_revision: 0,
            target_refs: vec!["command-selected".into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(roster.revision, 1);
    let ask = AiAgentAsk {
        question: "Check CPU-intensive processes and disk usage on this device".into(),
        client_message_id: "selected-command-input".into(),
        conversation_id: Some(intent.into()),
        client_timezone: "UTC".into(),
        target_refs: vec!["command-selected".into()],
        ..Default::default()
    };
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        if stream_resume {
            submit_owner_turn(
                connections.clone(),
                db.clone(),
                "selected-command-transport".into(),
                "live-command-browser".into(),
                String::new(),
                owner,
                String::new(),
                ask,
                Vec::new(),
            )
            .await;
            main_requests::SignalMainRequestExecutor::new(
                db.clone(),
                connections.clone(),
                crate::ai_agent_gate::global_ai_agent_gate(),
            )
            .scan_once(0)
            .await
            .unwrap();
        } else {
            run_turn(
                connections.clone(),
                db.clone(),
                "selected-command-transport".into(),
                "owner-browser".into(),
                String::new(),
                owner,
                String::new(),
                ask,
            )
            .await;
        }
    })
    .await
    .unwrap();
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .unwrap();
    let [permission] = snapshot.permission_requests.as_slice() else {
        panic!(
            "expected one selected-device approval, got {:?}: {:?}",
            snapshot.permission_requests,
            snapshot.messages.iter().rev().take(3).collect::<Vec<_>>()
        );
    };
    let confirmation = permission.exact_command().unwrap();
    assert_eq!(confirmation.target_device_id, "command-selected");
    assert_eq!(
        confirmation.target_session_id,
        "live-command-selected:desktop:worker"
    );
    assert_eq!(confirmation.proposal.command, "df -h");
    assert!(
        crate::entity::agent_action_item::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .is_empty()
    );
    if no_review {
        let (mut due, _) = crate::agent_approval_store::discover_default_review_roots(
            &db,
            0,
            64,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].request_id, permission.request_id);
        assert!(
            crate::approval_dispatch::process_pending_unattended_command(
                db.clone(),
                connections.clone(),
                due.remove(0),
            )
            .await
        );
    } else {
        let item = &permission.items[0];
        let decision = decide_permission_on(
            &db,
            connections.clone(),
            web::Json(PermissionDecisionBody {
                connection: None,
                conversation: None,
                session: Some(run.clone()),
                expected_run_request_id: None,
                request_id: permission.request_id.clone(),
                carrier_id: None,
                items: vec![PermissionDecisionItemBody {
                    item_id: item.item_id.clone(),
                    decision: PermissionItemDecisionBody::Approve {
                        resource_scope: item.resource_scope.clone(),
                        operation_scope: item.operation_scope.clone(),
                        export_destinations: vec![],
                        max_uses: 1,
                    },
                }],
            }),
        )
        .await
        .unwrap();
        let decision = actix_web::body::to_bytes(decision.into_body())
            .await
            .unwrap();
        let decision: Value = serde_json::from_slice(&decision).unwrap();
        assert_eq!(decision["data"]["state"], "approved", "{decision}");
    }
    let queued = if background {
        let ask = AiAgentAsk {
            question: "Check the next request".into(),
            client_message_id: "queued-after-command".into(),
            conversation_id: Some(intent.into()),
            client_timezone: "UTC".into(),
            ..Default::default()
        };
        let scope = desk_agent_protocol::AgentScope {
            granted: vec![],
            expires_at: None,
            policy_name: None,
        };
        let destination = crate::model_provider::load(&db)
            .await
            .unwrap()
            .destination_identity()
            .unwrap();
        let next = crate::agent_run_event_store::AppendUserFollowupParams {
            client_timezone: ask.client_timezone.clone(),
            temporary_conversation: None,
            event_id: ask.client_message_id.clone(),
            run_id: run.clone(),
            client_conversation_id: ask.conversation_id.clone(),
            actor_id: actor.clone(),
            device_id: String::new(),
            target_refs: vec![],
            surface: AgentSessionSurface::AiAgent,
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            read_context: Some(
                crate::agent_run_event_store::ReadContextSelection::capture(&[], &scope).unwrap(),
            ),
            current_scope: scope,
            message: model_bound_user_message(
                ask.client_message_id.clone(),
                ask.question.clone(),
                destination,
            )
            .unwrap(),
            created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            entered_secret_refs: Vec::new(),
            upload_ids: Vec::new(),
            explicit_skills: Vec::new(),
            device_upload_inputs: Vec::new(),
            verified_device_uploads: Vec::new(),
        };
        let request_id = if retired {
            None
        } else {
            let OwnerAdmissionResult::Queued { row: receipt, .. } =
                SignalAgentRunEventStore::new(db.clone())
                    .admit_user_input(
                        &next,
                        None,
                        OwnerAdmission::Enqueue {
                            ask: &ask,
                            limit: 4,
                            reply_connection_id: None,
                        },
                    )
                    .await
                    .unwrap()
            else {
                panic!("expected a queued request")
            };
            Some(receipt.request_id.clone())
        };
        Some((next, request_id))
    } else {
        None
    };
    let timeout = if no_review {
        std::time::Duration::from_secs(10)
    } else {
        SCENARIO_TIMEOUT
    };
    let result = tokio::time::timeout(timeout, async {
        tokio::join!(
            async {
                respond_to_selected_command(
                    &connections,
                    db.clone(),
                    peers.remove(0),
                    background,
                    no_review,
                )
                .await;
                if let Some((next, request_id)) = &queued {
                    let events = SignalAgentRunEventStore::new(db.clone());
                    if let Some(request_id) = request_id {
                        assert!(matches!(
                            events
                                .admit_user_input(
                                    next,
                                    None,
                                    OwnerAdmission::Activate {
                                        request_id,
                                        issue_source: None
                                    }
                                )
                                .await
                                .unwrap(),
                            OwnerAdmissionResult::Waiting
                        ));
                    } else {
                        // An explicit correction may retire A before its receipt is published.
                        assert_eq!(
                            events
                                .append_user_followup(next)
                                .await
                                .unwrap()
                                .input_revision,
                            snapshot.input_revision + 1
                        );
                        // Wait for the background resumed turn to converge (`Idle` or
                        // `save_superseded_session`) before publishing the late receipt.
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                        loop {
                            let row = crate::entity::agent_session::Entity::find()
                                .one(&db)
                                .await
                                .unwrap()
                                .unwrap();
                            let state =
                                desk_diagnose_core::session::PersistedAgentSession::decode_json(
                                    &row.state_json,
                                )
                                .unwrap();
                            if !state.turn_state.is_active() {
                                break;
                            }
                            assert!(
                                tokio::time::Instant::now() < deadline,
                                "timed out waiting for superseded turn to settle: {:?}",
                                state.turn_state
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                    crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
                        .publish_once()
                        .await
                        .unwrap();
                }
            },
            async {
                model.await.unwrap();
            },
            async {
                if let Some(peer) = browser_peer {
                    let (parent, browser) =
                        main_request::reply_for_input(&db, &actor, &run, snapshot.input_revision)
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(browser, "live-command-browser");
                    assert_permission_resume_frames(peer, &run, &parent).await;
                }
            },
        );
    })
    .await;
    if result.is_err() {
        let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .read_snapshot_for_subject(&run, &actor, "")
            .await
            .unwrap()
            .unwrap();
        panic!(
            "command transport timed out: terminal={:?}, tail={:?}",
            snapshot.terminal_error,
            snapshot.messages.iter().rev().take(4).collect::<Vec<_>>()
        );
    }
    let tasks = crate::entity::agent_exec_task::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let [task] = tasks.as_slice() else {
        panic!("expected one selected command")
    };
    assert_eq!(task.conversation_id, run);
    assert_eq!(task.target_connection_id, "live-command-selected");
    assert_eq!(task.status, crate::agent_exec_store::STATUS_DONE);
    if stream_resume {
        use desk_diagnose_core::approval_review::{ApprovalAuthorityStatus, ApprovalSource};
        use desk_diagnose_core::dynamic_run::PermissionRequestState;
        use desk_diagnose_core::session::PersistedAgentSession;
        use sea_orm::TransactionTrait;

        let txn = db.begin().await.unwrap();
        let row = crate::entity::agent_session::Entity::find()
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
        let mut next = permission.clone();
        next.request_id = "next-command-approval".into();
        assert_eq!(next.state, PermissionRequestState::Pending);
        session.add_permission_request(next.clone()).unwrap();
        let facts = crate::agent_approval_store::permission_authority_on(
            &txn,
            &session,
            &next.request_id,
            1,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
        let [current, previous] = facts.as_slice() else {
            panic!("expected both command requests for the selected device")
        };
        assert_eq!(current.status, ApprovalAuthorityStatus::Pending);
        assert_eq!(previous.status, ApprovalAuthorityStatus::Exhausted);
        assert!(matches!(
            &previous.source,
            ApprovalSource::PermissionItem { request_id, .. } if request_id == &permission.request_id
        ));
        txn.rollback().await.unwrap();
    }
    if background {
        assert_eq!(
            task.delivery_state,
            crate::agent_exec_store::DELIVERY_CONSUMED
        );
        let row = crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let session =
            desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                .unwrap();
        assert!(session.pending_auto_triggers.is_empty());
        if retired {
            assert_eq!(session.input_revision, snapshot.input_revision + 1);
            assert_eq!(session.automation_turns_used, 0);
            // The newer input retires only the original request's follow-up:
            // the result itself joins the conversation for the next turn.
            assert!(
                session
                    .conversation
                    .iter()
                    .any(|message| message.text.contains("SELECTED_DISK_RECEIPT"))
            );
            assert!(
                task.result_text
                    .as_deref()
                    .unwrap()
                    .contains("SELECTED_DISK_RECEIPT")
            );
            return;
        }
        assert_eq!(session.input_revision, snapshot.input_revision);
        assert_eq!(session.automation_turns_used, 1);
        let (next, request_id) = queued.unwrap();
        let request_id = request_id.unwrap();
        let receipt = SignalAgentRunEventStore::new(db)
            .admit_user_input(
                &next,
                None,
                OwnerAdmission::Activate {
                    issue_source: None,
                    request_id: &request_id,
                },
            )
            .await
            .unwrap()
            .native()
            .unwrap();
        assert_eq!(receipt.input_revision, session.input_revision + 1);
    }
}

#[actix_web::test]
async fn a_template_command_runs_exempt_under_ai_review() {
    run_exempt_command(desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode::AiReview)
        .await;
}

#[actix_web::test]
async fn a_template_command_runs_exempt_under_manual_review() {
    run_exempt_command(desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode::Manual)
        .await;
}

#[actix_web::test]
async fn a_template_command_runs_exempt_under_no_review() {
    run_exempt_command(desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode::NoReview)
        .await;
}

/// A built-in template command on the selected device runs directly in every
/// approval mode: no permission request, no pause, and the device receives
/// the exemption as its authorization. Storage holds the call's own
/// exemption grant and, once the result is saved, no exemption record.
async fn run_exempt_command(mode: desk_agent_protocol::ai_agent::approval_mode::AgentApprovalMode) {
    use desk_agent_protocol::ai_agent::approval_mode::{
        AgentApprovalMode, UpdateAgentApprovalMode,
    };
    use desk_agent_protocol::capability_grant::{CapabilityGrant, CapabilityGrantIssuer};
    use desk_agent_protocol::exec::ApprovalExemption;
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::model::os::OperationSystemEnum;
    use serde_json::{Value, json};

    static DEVICE_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _fixture = DEVICE_FIXTURE.lock().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("exempt-command-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            exec_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let now = desk_agent_data_store::datetime::utc_now();
    let id = "exempt-selected";
    crate::device_code_store::get_or_create(&db, id)
        .await
        .unwrap();
    let peer = register_request_device(&connections, id, id, OperationSystemEnum::Linux).await;
    let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
    cache.remove_connection(&format!("live-{id}"));
    cache
        .update(
            &format!("live-{id}"),
            ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at: (now
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(2),
                    ))
                .to_rfc3339(),
                server_api_version: 1,
                os: "linux".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "desktop:worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: mode == AgentApprovalMode::NoReview,
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: Capability::ShellExecConfirmed,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::Terminal,
                        version: "1".into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }],
                context_references: vec![],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    let intent = "exempt-command-conversation";
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let actor = owner.to_string();
    let run = derive_agent_conversation_key(&actor, AgentConversationScope::Personal, intent);
    let model_db = db.clone();
    let model_run = run.clone();
    let model_actor = actor.clone();
    let model = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_reply(&listener, |_| {
            memory_sse(
                json!({"tool_calls":[{"index":0,"id":"template-call","type":"function","function":{
                    "name":"exec_command","arguments":json!({
                    "target_ref":"exempt-selected","shell":"bash","command":"docker ps","timeout_ms":1000
                    }).to_string()
                }}]}),
                "tool_calls",
            )
        })
        .await;
        if mode != AgentApprovalMode::AiReview {
            assert!(
                crate::agent_approval_store::save_preference(
                    &model_db,
                    &model_actor,
                    UpdateAgentApprovalMode {
                        session: model_run,
                        expected_revision: 1,
                        mode,
                        no_review_confirmation_id: (mode == AgentApprovalMode::NoReview)
                            .then(|| "fixture-owner-confirmation".into()),
                    },
                )
                .await
                .unwrap()
                .is_some()
            );
        }
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert!(
                request["messages"].to_string().contains("EXEMPT_RECEIPT"),
                "{request}"
            );
            memory_sse(json!({"content":"Listed the containers."}), "stop")
        })
        .await;
    });
    let roster = crate::controller::ai_agent_session::update_roster(
        &db,
        &crate::controller::ai_agent_session::AiAgentDeviceRosterBody {
            conversation: intent.into(),
            expected_revision: 0,
            target_refs: vec![id.into()],
        },
    )
    .await
    .unwrap();
    assert_eq!(roster.revision, 1);
    let ask = AiAgentAsk {
        question: "List the containers on this device".into(),
        client_message_id: "exempt-command-input".into(),
        conversation_id: Some(intent.into()),
        client_timezone: "UTC".into(),
        target_refs: vec![id.into()],
        ..Default::default()
    };
    let device_db = db.clone();
    let device_connections = connections.clone();
    tokio::time::timeout(SCENARIO_TIMEOUT, async {
        tokio::join!(
            run_turn(
                connections.clone(),
                db.clone(),
                "exempt-command-transport".into(),
                "owner-browser".into(),
                String::new(),
                owner,
                String::new(),
                ask,
            ),
            respond_to_exempt_command(&device_connections, device_db, peer),
            async { model.await.unwrap() },
        );
    })
    .await
    .unwrap();
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .unwrap();
    assert!(
        snapshot.permission_requests.is_empty(),
        "{:?}",
        snapshot.permission_requests
    );
    let tasks = crate::entity::agent_exec_task::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let [task] = tasks.as_slice() else {
        panic!("expected one exempt command")
    };
    assert_eq!(task.status, crate::agent_exec_store::STATUS_DONE);
    let grants = crate::entity::agent_capability_grant::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let [grant] = grants.as_slice() else {
        panic!("expected the call's own exemption grant")
    };
    let issued: CapabilityGrant = serde_json::from_str(&grant.issued_payload_json).unwrap();
    assert_eq!(
        issued.issued_by,
        CapabilityGrantIssuer::ApprovalExemption(ApprovalExemption::CommandTemplate)
    );
    assert_eq!(issued.remaining_uses, 1);
    assert_eq!(grant.remaining_uses, 0);
    // Reopened from storage: the result is saved and the record is gone.
    let row = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let session =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert!(session.command_exemptions.is_empty());
    assert!(session.permission_requests.is_empty());
    assert!(
        session
            .conversation
            .iter()
            .any(
                |message| message.tool_call_id.as_deref() == Some("template-call")
                    && message.text.contains("EXEMPT_RECEIPT")
            )
    );
}

async fn respond_to_exempt_command(
    connections: &SharedConnectionMap,
    db: crate::config::connection::DatabaseConnection,
    peer: actix_web::HttpResponse,
) {
    use desk_agent_protocol::edge_exec::{
        EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
    };
    use desk_agent_protocol::exec::{ApprovalExemption, ExecAuthorization};
    use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
    use desk_signal_facade::service::EdgeExecObserver;

    let frame = receive_device_frame(peer).await;
    assert_eq!(frame.signaling_type, SignalingType::ExecuteEdgePlan);
    let payload: serde_json::Value = frame.get_data().unwrap();
    let request: EdgeExecRequestPayload = serde_json::from_value(payload["inner"].clone()).unwrap();
    let EdgeExecRequestPayload::Agentic { plan, .. } = request;
    assert_eq!(plan.program, "docker");
    assert_eq!(plan.template_id, "docker_ps");
    assert_eq!(
        plan.authorization,
        ExecAuthorization::ApprovalExemption(ApprovalExemption::CommandTemplate)
    );
    // The device sees the exemption grant as its approval id.
    assert!(plan.approval_id.0.starts_with("exempt-call-"));
    let payload = EdgeExecResultPayload {
        request_id: frame.request_id.clone(),
        disposition: EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                duration_ms: 1,
                redactions: vec![],
                streams: ExecOutputStreams::Split {
                    stdout: "EXEMPT_RECEIPT".into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                file_changes: None,
            })),
        },
    };
    let frame = SignalingModel::new(
        &frame.request_id,
        SignalingType::EdgeExecutionCompleted,
        None,
        None,
        Some(serde_json::to_value(payload).unwrap()),
        None,
    );
    let source = connections
        .read()
        .await
        .current_oss_server("exempt-selected")
        .unwrap()
        .clone();
    crate::agent_exec::SignalEdgeExecObserver::new(
        crate::agent_exec::global_agent_exec_pending(),
        db,
    )
    .on_edge_exec_result(&source, &frame)
    .await;
}

async fn assert_permission_resume_frames(
    peer: actix_web::HttpResponse,
    session: &str,
    parent: &str,
) {
    use actix_http::ws::{Codec, Frame};
    use actix_web::body::MessageBody;
    use desk_agent_protocol::agent_event::AgentEventKind;
    use tokio_util::codec::Decoder;

    let mut body = std::pin::pin!(peer.into_body());
    let mut codec = Codec::new().client_mode();
    let mut buffer = bytes::BytesMut::new();
    let mut resume = None;
    let mut partial = false;
    loop {
        let chunk = std::future::poll_fn(|cx| body.as_mut().poll_next(cx))
            .await
            .unwrap()
            .unwrap();
        buffer.extend_from_slice(&chunk);
        while let Some(Frame::Text(text)) = codec.decode(&mut buffer).unwrap() {
            let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
            let event: AiAgentEvent = frame.get_data().unwrap();
            if event.kind == AgentEventKind::TurnStarted
                && event.main_request_id.as_deref() == Some(parent)
            {
                assert_eq!(event.main_request_session_id.as_deref(), Some(session));
                assert_ne!(event.request_id, parent);
                resume = Some(event.request_id.clone());
            }
            if resume.as_deref() == Some(&event.request_id) {
                partial |= event.kind == AgentEventKind::Partial;
                if event.kind == AgentEventKind::Answer {
                    assert!(partial);
                    assert_eq!(event.answer.as_deref(), Some("Received the disk report."));
                    return;
                }
            }
        }
    }
}

async fn respond_to_selected_command(
    connections: &SharedConnectionMap,
    db: crate::config::connection::DatabaseConnection,
    peer: actix_web::HttpResponse,
    background: bool,
    no_review: bool,
) {
    use desk_agent_protocol::edge_exec::{
        EdgeExecDisposition, EdgeExecRequestPayload, EdgeExecResultPayload,
    };
    use desk_agent_protocol::{AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput};
    use desk_signal_facade::service::EdgeExecObserver;

    let frame = receive_device_frame(peer).await;
    assert_eq!(frame.signaling_type, SignalingType::ExecuteEdgePlan);
    assert_eq!(
        frame.to_connection_id.as_deref(),
        Some("live-command-selected")
    );
    let payload: serde_json::Value = frame.get_data().unwrap();
    let request: EdgeExecRequestPayload = serde_json::from_value(payload["inner"].clone()).unwrap();
    let EdgeExecRequestPayload::Agentic { plan, .. } = request;
    assert_eq!(plan.argv.last().map(String::as_str), Some("df -h"));
    // A read-only command has no snapshot roots and names no backup namespace.
    assert!(plan.snapshot_roots.is_empty());
    assert!(payload["authz"]["session_id"].is_null());
    assert!(payload["authz"].get("file_recovery_registration").is_none());
    use desk_agent_protocol::exec::ExecAuthorization;
    if no_review {
        let ExecAuthorization::OwnerNoReview(proof) = &plan.authorization else {
            panic!("expected an exact owner no-review proof");
        };
        assert_eq!(proof.confirmation_id, "fixture-owner-confirmation");
        assert_eq!(proof.mode_revision, 2);
    } else {
        assert_eq!(plan.authorization, ExecAuthorization::PerAction);
    }
    if background {
        tokio::time::sleep(std::time::Duration::from_secs(9)).await;
    }
    let payload = EdgeExecResultPayload {
        request_id: frame.request_id.clone(),
        disposition: EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                duration_ms: 1,
                redactions: vec![],
                streams: ExecOutputStreams::Split {
                    stdout: "SELECTED_DISK_RECEIPT".into(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                file_changes: None,
            })),
        },
    };
    let frame = SignalingModel::new(
        &frame.request_id,
        SignalingType::EdgeExecutionCompleted,
        None,
        None,
        Some(serde_json::to_value(payload).unwrap()),
        None,
    );
    let source = connections
        .read()
        .await
        .current_oss_server("command-selected")
        .unwrap()
        .clone();
    crate::agent_exec::SignalEdgeExecObserver::new(
        crate::agent_exec::global_agent_exec_pending(),
        db,
    )
    .on_edge_exec_result(&source, &frame)
    .await;
}

#[actix_web::test]
async fn personal_input_reads_selected_devices_then_runs_the_queued_followup() {
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::model::os::OperationSystemEnum;
    use serde_json::json;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("selected-read-model".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let now = desk_agent_data_store::datetime::utc_now();
    let mut peers = Vec::new();
    for (id, platform) in [
        ("compare-mac", OperationSystemEnum::Mac),
        ("compare-linux", OperationSystemEnum::Linux),
        ("other-device", OperationSystemEnum::Windows),
    ] {
        crate::device_code_store::get_or_create(&db, id)
            .await
            .unwrap();
        let peer = register_request_device(&connections, id, id, platform).await;
        crate::computer_use_readiness::global_computer_use_readiness_cache()
            .update(
                &format!("live-{id}"),
                ComputerUseReadiness {
                    schema_version: COMPUTER_USE_SCHEMA_VERSION,
                    revision: 1,
                    observed_at: now.to_rfc3339(),
                    expires_at: (now
                        + desk_agent_data_store::datetime::database_interval(
                            jiff::SignedDuration::from_mins(5),
                        ))
                    .to_rfc3339(),
                    server_api_version: 1,
                    os: "linux".into(),
                    interactive_user_home: None,
                    exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                    exec_identity: desk_agent_protocol::exec::ExecIdentity {
                        elevated: false,
                        system: false,
                        root: false,
                    },
                    interactive_session_incarnation: "selected-read-worker".into(),
                    local_ceiling_revision: 1,
                    unattended_command_execution: false,
                    capabilities: vec![ComputerUseCapabilityReadiness {
                        capability: Capability::SystemInfo,
                        adapter: ComputerUseAdapterRef {
                            kind: ComputerUseAdapterKind::SystemDiagnostics,
                            version: "1".into(),
                        },
                        supported: true,
                        ready: true,
                        reason: None,
                    }],
                    context_references: vec![],
                },
                desk_agent_data_store::datetime::from_database(now).unwrap(),
            )
            .unwrap();
        peers.push(peer);
    }
    let model = actix_web::rt::spawn(async move {
        let first = capture_request_with_tool_or_describe(&listener, "read_system_info", |request| {
            let schema = request["tools"].as_array().unwrap().iter()
                .find(|tool| tool["function"]["name"] == "read_system_info").unwrap();
            assert_eq!(schema["function"]["parameters"]["required"], json!(["target_ref"]));
            let calls = ["compare-mac", "compare-linux", "other-device"].into_iter()
                .enumerate().map(|(index, target)| json!({
                    "index": index, "id": format!("read-{target}"), "type": "function",
                    "function": { "name": "read_system_info", "arguments": json!({"target_ref":target}).to_string() }
                })).collect::<Vec<_>>();
            memory_sse(json!({"tool_calls":calls}), "tool_calls")
        }).await;
        let answer = memory_sse(json!({"content":"Compared both selected devices"}), "stop");
        let (second, _) = capture_openai_answer_with_title(&listener, &answer).await;
        let followup = capture_one_openai_request_with_sse(
            &listener,
            &memory_sse(json!({"content":"The follow-up ran"}), "stop"),
        )
        .await;
        [first, second, followup]
    });
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let turn = run_turn(
        connections.clone(),
        db.clone(),
        "selected-read-request".into(),
        "owner-browser".into(),
        String::new(),
        owner,
        String::new(),
        AiAgentAsk {
            target_refs: vec!["compare-mac".into(), "compare-linux".into()],
            question: "Compare the operating system versions of these two devices".into(),
            client_message_id: "selected-read-message".into(),
            conversation_id: Some("selected-read-conversation".into()),
            client_timezone: "UTC".into(),
            ..Default::default()
        },
    );
    let mac = respond_to_system_info(
        &connections,
        "compare-mac",
        peers.remove(0),
        "fixture-macos-version",
    );
    let linux = respond_to_system_info(
        &connections,
        "compare-linux",
        peers.remove(0),
        "fixture-linux-version",
    );
    tokio::time::timeout(SCENARIO_TIMEOUT, async { tokio::join!(turn, mac, linux) })
        .await
        .unwrap();
    let work = crate::entity::agent_action_item::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let mut targets = work
        .iter()
        .map(|item| item.target_device_id.as_str())
        .collect::<Vec<_>>();
    targets.sort_unstable();
    assert_eq!(targets, ["compare-linux", "compare-mac"]);

    let followup = AiAgentAsk {
        question: "Summarize the differences".into(),
        client_message_id: "selected-read-followup".into(),
        conversation_id: Some("selected-read-conversation".into()),
        client_timezone: "UTC".into(),
        ..Default::default()
    };
    submit_owner_turn(
        connections.clone(),
        db.clone(),
        "selected-read-followup-frame".into(),
        "owner-browser".into(),
        String::new(),
        owner,
        String::new(),
        followup.clone(),
        Vec::new(),
    )
    .await;
    let [row]: [_; 1] = main_request::recovery_heads(&db, 0, 2)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(row.client_message_id, followup.client_message_id);
    let executor = main_requests::SignalMainRequestExecutor::new(
        db.clone(),
        connections,
        crate::ai_agent_gate::global_ai_agent_gate(),
    );
    tokio::time::timeout(SCENARIO_TIMEOUT, executor.scan_once(0))
        .await
        .unwrap()
        .unwrap();
    let activated = desk_agent_data_store::entity::agent_main_request::Entity::find_by_id(row.id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(activated.input_revision, Some(2));
    let [_, response, followup_request] = tokio::time::timeout(MODEL_IO_TIMEOUT, model)
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8(response).unwrap();
    assert!(response.contains("fixture-macos-version"));
    assert!(response.contains("fixture-linux-version"));
    assert!(
        String::from_utf8(followup_request)
            .unwrap()
            .contains(&followup.question)
    );
    let snapshot = crate::agent_session_store::SignalAgentSessionStore::new(db)
        .read_snapshot_for_subject(&row.conversation_id, &row.actor_id, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        latest_committed_answer(&snapshot).as_deref(),
        Some("The follow-up ran")
    );
}

pub(super) async fn respond_to_system_info(
    connections: &SharedConnectionMap,
    target: &str,
    peer: actix_web::HttpResponse,
    version: &str,
) {
    use desk_agent_protocol::{
        AgentOutcome, CpuInfo, MemoryInfo, OperationOutput, ReadContextOutput, SystemInfoOutput,
        remote_tool::{RemoteToolOutput, RemoteToolRequest, RemoteToolResponse},
    };
    use desk_signal_facade::service::RemoteToolObserver;

    let frame = receive_device_frame(peer).await;
    assert_eq!(frame.signaling_type, SignalingType::InvokeRemoteTool);
    let read: RemoteToolRequest = frame.get_data().unwrap();
    assert_eq!(read.envelope.target.device_id, target);
    assert!(matches!(
        read.envelope.operation.input,
        desk_agent_protocol::ReadContextInput {
            kind: desk_agent_protocol::ContextKind::SystemInfo(_),
        }
    ));
    let result = RemoteToolOutput {
        outcome: AgentOutcome::Ok(OperationOutput::ReadContext(ReadContextOutput::SystemInfo(
            SystemInfoOutput {
                hostname: target.into(),
                os: target.into(),
                os_version: version.into(),
                arch: "arm64".into(),
                uptime_seconds: 1,
                cpu: CpuInfo {
                    usage_percent: 0.0,
                    logical_cores: 4,
                },
                memory: MemoryInfo {
                    total_bytes: 2,
                    used_bytes: 1,
                },
                disks: vec![],
            },
        ))),
        image: None,
        document_preview: None,
        document_preview_page: None,
    };
    let source = connections
        .read()
        .await
        .current_oss_server(target)
        .unwrap()
        .clone();
    let observer = crate::remote_tool_edge::SignalRemoteToolObserver::new(
        crate::remote_tool_edge::global_remote_tool_pending(),
    );
    for chunk in desk_diagnose_core::chunk::chunk_bytes(
        &read.request_id,
        &serde_json::to_vec(&result).unwrap(),
        256,
    ) {
        let response = SignalingModel::new(
            "selected-read-result",
            SignalingType::RemoteToolOutputUpdated,
            None,
            None,
            Some(serde_json::to_value(RemoteToolResponse::Chunk(chunk)).unwrap()),
            None,
        );
        observer.on_remote_tool_response(&source, &response).await;
    }
}

#[actix_web::test]
async fn personal_selected_desktop_read_and_whole_screen_resume_on_signal() {
    run_selected_device_reads(SelectedReadScenario::Desktop).await;
}

#[actix_web::test]
async fn personal_selected_window_capture_resumes_on_the_observed_device() {
    run_selected_device_reads(SelectedReadScenario::Window).await;
}

fn current_terminal_ref() -> ObjectRef {
    ObjectRef {
        token: "selected-terminal-reference".into(),
        snapshot_id: "terminal-snapshot".into(),
        object_kind: ObjectKind::TerminalOutput,
        expires_at: desk_utils::datetime::rfc3339(
            jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
        ),
    }
}

#[test]
fn personal_input_rejects_terminal_snapshot_even_with_one_selected_device() {
    let mut ask = AiAgentAsk {
        question: "Read the latest output".into(),
        conversation_id: Some("personal-terminal".into()),
        client_message_id: "personal-terminal-message".into(),
        client_timezone: "UTC".into(),
        target_refs: vec!["selected-terminal-device".into()],
        ..Default::default()
    };
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    validate_input_source(&ask, owner, true, "", None, false).unwrap();
    ask.terminal_output_ref = Some(current_terminal_ref());
    assert!(validate_input_source(&ask, owner, true, "", None, false).is_err());
}

#[actix_web::test]
async fn fixed_terminal_snapshot_resumes_before_the_first_model_call() {
    run_selected_device_reads(SelectedReadScenario::Terminal).await;
}

#[actix_web::test]
async fn personal_selected_directory_snapshot_resumes_on_signal() {
    run_selected_device_reads(SelectedReadScenario::Directory).await;
}

#[actix_web::test]
async fn personal_selected_live_document_resumes_on_signal() {
    run_selected_device_reads(SelectedReadScenario::LiveDocument).await;
}

enum SelectedReadScenario {
    Desktop,
    Window,
    Terminal,
    Directory,
    LiveDocument,
}

fn cache_selected_device_readiness(
    device: &str,
    capabilities: Vec<desk_agent_protocol::computer_use::ComputerUseCapabilityReadiness>,
    live: bool,
) {
    use desk_agent_protocol::{Capability, computer_use::*};
    let now = desk_agent_data_store::datetime::utc_now();
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .update(
            &format!("live-{device}"),
            ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at: (now
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_mins(5),
                    ))
                .to_rfc3339(),
                server_api_version: 1,
                os: "macos".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "selected-desktop-worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                capabilities,
                context_references: live
                    .then(|| ComputerUseContextReference {
                        capability: Capability::DocumentLiveInspect,
                        object_ref: ObjectRef {
                            token: "selected-live-pages".into(),
                            snapshot_id: "selected-live-snapshot".into(),
                            object_kind: ObjectKind::Document,
                            expires_at: (now
                                + desk_agent_data_store::datetime::database_interval(
                                    jiff::SignedDuration::from_mins(5),
                                ))
                            .to_rfc3339(),
                        },
                    })
                    .into_iter()
                    .collect(),
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
}

async fn run_selected_device_reads(scenario: SelectedReadScenario) {
    use super::desktop_permission::concrete_review_reply;
    use super::permission_object::tool_reply_with_id;
    use crate::config::ConfigConnection;
    use crate::controller::ai_agent_session::{PermissionDecisionBody, decide_permission_on};
    use desk_agent_protocol::{Capability, computer_use::*};
    use desk_signal_facade::model::os::OperationSystemEnum;
    use sea_orm::{ColumnTrait, QueryFilter};
    use serde_json::{Value, json};

    let window = matches!(scenario, SelectedReadScenario::Window);
    let terminal = matches!(scenario, SelectedReadScenario::Terminal);
    let files = matches!(scenario, SelectedReadScenario::Directory);
    let live = matches!(scenario, SelectedReadScenario::LiveDocument);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reviewer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reviewer_address = reviewer.local_addr().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("desktop.db").display()
    );
    let db = crate::config::test_support::Database::connect(url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("selected-desktop-model".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            supports_image_input: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let cases = if files {
        vec![
            ("selected-file-device", "inspect_files"),
            ("selected-file-peer", "inspect_files"),
            ("selected-file-device", "inspect_spreadsheets"),
            ("selected-file-device", "preview_document"),
        ]
    } else if live {
        vec![("selected-live-device", "inspect_live_document")]
    } else if terminal {
        vec![("selected-terminal-device", "read_terminal_output")]
    } else if window {
        vec![
            ("selected-window", "inspect_desktop_ui"),
            ("selected-window", "read_current_screen"),
        ]
    } else {
        vec![
            ("selected-desktop-a", "inspect_desktop_session"),
            ("selected-desktop-b", "read_current_screen"),
        ]
    };
    let second_answer = if files {
        "Selected spreadsheet read complete."
    } else if window {
        "Selected window capture complete."
    } else {
        "Selected device read complete."
    };
    let mut peers = std::collections::BTreeMap::new();
    for device in cases
        .iter()
        .map(|(device, _)| *device)
        .collect::<std::collections::BTreeSet<_>>()
    {
        crate::device_code_store::get_or_create(&db, device)
            .await
            .unwrap();
        peers.insert(
            device,
            register_request_device(&connections, device, device, OperationSystemEnum::Mac)
                .await
                .into_body(),
        );
        let capabilities = cases
            .iter()
            .filter(|(id, _)| *id == device)
            .map(|(_, name)| {
                let (capability, kind) = match *name {
                    "inspect_files" => (
                        Capability::FileMetadataRead,
                        ComputerUseAdapterKind::FileSystem,
                    ),
                    "inspect_live_document" => (
                        Capability::DocumentLiveInspect,
                        ComputerUseAdapterKind::IworkPages,
                    ),
                    "inspect_spreadsheets" => (
                        Capability::SpreadsheetFileInspect,
                        ComputerUseAdapterKind::FileSystem,
                    ),
                    "preview_document" => (
                        Capability::DocumentPreview,
                        ComputerUseAdapterKind::DocumentConversion,
                    ),
                    "read_terminal_output" => (
                        Capability::TerminalOutputRead,
                        ComputerUseAdapterKind::Terminal,
                    ),
                    "read_current_screen" => (
                        Capability::ScreenCaptureCurrent,
                        ComputerUseAdapterKind::ScreenCapture,
                    ),
                    "inspect_desktop_ui" => (
                        Capability::DesktopUiInspect,
                        ComputerUseAdapterKind::MacosAccessibility,
                    ),
                    _ => (
                        Capability::DesktopSessionInspect,
                        ComputerUseAdapterKind::MacosAccessibility,
                    ),
                };
                ComputerUseCapabilityReadiness {
                    capability,
                    adapter: ComputerUseAdapterRef {
                        kind,
                        version: if capability == Capability::DocumentLiveInspect {
                            desk_diagnose_core::ai_agent::IWORK_ADAPTER_VERSION
                        } else {
                            "1"
                        }
                        .into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }
            })
            .collect();
        cache_selected_device_readiness(device, capabilities, live);
    }
    let needs_title = move |target: &str, name: &str| {
        if files {
            name == "inspect_files" && target == "selected-file-device"
        } else {
            !window || name != "read_current_screen"
        }
    };
    let (title_sent, mut titles) = tokio::sync::mpsc::unbounded_channel();
    let model_cases = cases.clone();
    let gateway = actix_web::rt::spawn(async move {
        let mut listed_files = std::collections::BTreeMap::<(String, String), String>::new();
        for (target, name) in model_cases {
            let read_id = format!("proposal-{target}-{name}");
            let directory = if target == "selected-file-peer" {
                "d2"
            } else {
                "d1"
            };
            if name == "inspect_files" {
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    let tool = request["tools"].as_array().unwrap().iter().find(|tool| tool["function"]["name"] == "request_directory").expect("directory proposal tool is callable");
                    assert!(tool["function"]["parameters"]["properties"].get("target_ref").is_some());
                    assert!(!tool["function"]["parameters"]["required"].as_array().unwrap().contains(&json!("target_ref")));
                    tool_reply_with_id(&format!("directory-{target}"), "request_directory", json!({"target_ref":target,"path":"/fixture-folder","purpose":"List the chosen directory"}))
                }).await;
            }
            // Read the proposed ID after the owner decision has reached the loop.
            let mut directory_exact = None;
            let exact = match (window, name) {
                (_, "inspect_files") => json!({}),
                (_, "inspect_spreadsheets") => {
                    json!({"sources":[{"file":listed_files[&(target.into(), "selected.xlsx".into())]}]})
                }
                (_, "preview_document") => {
                    json!({"source":{"file":listed_files[&(target.into(), "notes.txt".into())]}})
                }
                (true, "read_current_screen") => json!({"window_id":"w1"}),
                (true, "inspect_desktop_ui") => json!({"query":"Calendar"}),
                _ => json!({}),
            };
            if name == "inspect_spreadsheets" {
                capture_request_with_tool_or_describe(&listener, name, |_| {
                    let mut wrong = exact.clone();
                    wrong["target_ref"] = json!("selected-file-peer");
                    tool_reply_with_id("wrong-file-device", name, wrong)
                })
                .await;
            }
            if name == "inspect_spreadsheets" {
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    assert!(
                        request["messages"].as_array().unwrap().iter().any(
                            |m| m["role"] == "tool" && m["tool_call_id"] == "wrong-file-device"
                        )
                    );
                    let other =
                        &listed_files[&("selected-file-peer".into(), "selected.xlsx".into())];
                    assert_ne!(exact["sources"][0]["file"], json!(other));
                    let mut mixed = exact.clone();
                    mixed["sources"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"file":other}));
                    tool_reply_with_id("mixed-file-devices", name, mixed)
                })
                .await;
            }
            if !terminal {
                capture_request_with_tool_or_describe(&listener, name, |request| {
                    if name == "inspect_spreadsheets" {
                        assert!(
                            request["messages"].as_array().unwrap().iter().any(|m| {
                                m["tool_call_id"] == "mixed-file-devices" && m["role"] == "tool"
                            }),
                            "the mismatched device must return to the model before any approval"
                        );
                    }
                    if name == "inspect_files" {
                        directory_exact = Some(json!({"directory":directory}));
                        assert!(request["messages"].to_string().contains(directory));
                    }
                    // A directory or file handle identifies the device for the direct read.
                    let mut direct = directory_exact.as_ref().unwrap_or(&exact).clone();
                    if !files {
                        direct["target_ref"] = json!(target);
                    }
                    tool_reply_with_id(&read_id, name, direct)
                })
                .await;
            }
            // Once approved, the server runs the paused read; the next model
            // request already carries its result.
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let messages = request["messages"].to_string();
                if name == "read_current_screen" {
                    assert!(messages.contains("data:image/png;base64,"), "{messages}");
                } else if name == "inspect_spreadsheets" {
                    assert!(messages.contains("selected-workbook-data"), "{messages}");
                } else if name == "preview_document" {
                    assert!(
                        messages.contains("preview-on-selected-device"),
                        "{messages}"
                    );
                    assert!(!messages.contains("data:image/png;base64,"), "{messages}");
                } else if name == "inspect_files" {
                    let listing: Value = request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|m| m["role"] == "tool" && m["tool_call_id"] == read_id)
                        .and_then(|m| serde_json::from_str(m["content"].as_str()?).ok())
                        .expect("model received the directory listing");
                    assert_eq!(listing["directory"], directory);
                    for entry in listing["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .chain(listing["directories"].as_array().into_iter().flatten())
                    {
                        if let Some(file) = entry["file"].as_str() {
                            assert!(file.starts_with('f'));
                            listed_files.insert(
                                (target.into(), entry["name"].as_str().unwrap().to_string()),
                                file.to_string(),
                            );
                        }
                    }
                    assert!(messages.contains("fixture-folder"), "{messages}");
                } else if live {
                    assert!(
                        messages.contains("selected-live-document-content"),
                        "{messages}"
                    );
                } else if terminal {
                    assert!(messages.contains("selected-terminal-marker"), "{messages}");
                    assert!(!messages.contains("selected-terminal-reference"));
                } else if window {
                    assert!(messages.contains("Fixture Calendar window"), "{messages}");
                } else {
                    assert!(messages.contains("fixture-display"), "{messages}");
                }
                let answer = if name == "preview_document" {
                    "Selected preview complete."
                } else if target == "selected-file-peer" {
                    "Second directory listed."
                } else if matches!(name, "read_current_screen" | "inspect_spreadsheets") {
                    second_answer
                } else {
                    "Selected device read complete."
                };
                memory_sse(json!({"content":answer}), "stop")
            })
            .await;
            if needs_title(target, name) {
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    assert!(
                        request["messages"][0]["content"]
                            .as_str()
                            .unwrap()
                            .contains("Create a short conversation title")
                    );
                    memory_sse(json!({"content":r#"{"title":"Selected device"}"#}), "stop")
                })
                .await;
                title_sent.send(name).unwrap();
            }
        }
    });
    for (index, (target, name)) in cases.into_iter().enumerate() {
        let intent = if files {
            "selected-file-run".into()
        } else if window {
            "selected-window-run".into()
        } else {
            format!("selected-desktop-run-{index}")
        };
        let actor = owner.to_string();
        let storage = if terminal { target } else { "" };
        let connection = terminal.then(|| format!("live-{target}"));
        let run = if terminal {
            derive_conversation_key(&actor, target, Some(&intent), "desktop-0")
        } else {
            derive_agent_conversation_key(&actor, AgentConversationScope::Personal, &intent)
        };
        let store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
        let targets = if files {
            vec!["selected-file-device".into(), "selected-file-peer".into()]
        } else {
            vec![target.into()]
        };
        if files && index == 0 {
            use desk_agent_data_store::device_roster::{personal_selection_key, replace};
            replace(
                &db,
                &actor,
                &personal_selection_key(&run),
                0,
                targets.clone(),
            )
            .await
            .unwrap();
        }
        let attachment_ids = if live {
            use desk_agent_data_store::device_roster::{personal_selection_key, replace};
            use desk_agent_protocol::ai_agent::{AiAgentContextUpdate, AiAgentConversationTarget};
            replace(
                &db,
                &actor,
                &personal_selection_key(&run),
                0,
                vec![target.into()],
            )
            .await
            .unwrap();
            update_context(
                connections.clone(),
                db.clone(),
                "select-pages-request".into(),
                "owner-browser".into(),
                format!("live-{target}"),
                owner,
                target.into(),
                AiAgentContextUpdate {
                    conversation_id: intent.clone(),
                    conversation_target: AiAgentConversationTarget::SelectableDevices,
                    client_request_id: "select-pages".into(),
                    selected_capability_ids: vec!["document.live.inspect".into()],
                },
            )
            .await;
            let snapshot = store
                .read_snapshot_for_subject(&run, &actor, storage)
                .await
                .unwrap()
                .expect("live selection created the account conversation");
            let [attachment] = snapshot.context_attachments.as_slice() else {
                panic!("expected one Pages selection");
            };
            assert_eq!(attachment.device_id, target);
            vec![attachment.attachment_id.clone()]
        } else {
            Vec::new()
        };
        let turn = run_turn(
            connections.clone(),
            db.clone(),
            format!("desktop-{index}"),
            "owner-browser".into(),
            connection.clone().unwrap_or_default(),
            owner,
            storage.into(),
            AiAgentAsk {
                terminal_output_ref: terminal.then(current_terminal_ref),
                target_refs: if terminal { Vec::new() } else { targets },
                selected_attachment_ids: attachment_ids,
                question: if terminal {
                    "Read the selected terminal output"
                } else if live {
                    "Read the selected Pages document"
                } else if files {
                    "List the selected directory"
                } else if index == 0 {
                    "Read desktop information"
                } else if window {
                    "Capture the Calendar window we just identified"
                } else {
                    "Capture the whole display"
                }
                .into(),
                client_message_id: format!("desktop-message-{index}"),
                conversation_id: Some(intent.clone()),
                client_timezone: "UTC".into(),
                ..Default::default()
            },
        );
        let decided_request_id: Option<String> = if name == "inspect_files" {
            let decide_directory = async {
                use desk_agent_protocol::ai_agent::{
                    AiAgentConversationTarget, AiAgentObjectContextUpdate,
                };
                respond_to_selected_desktop(
                    &connections,
                    target,
                    peers.get_mut(target).unwrap(),
                    "resolve_directory",
                    false,
                )
                .await;
                let (id, revision) = loop {
                    let snapshot = store
                        .read_snapshot_for_subject(&run, &actor, storage)
                        .await
                        .unwrap()
                        .unwrap();
                    // The owner decides once the requesting turn paused on it.
                    if let Some(record) = snapshot
                        .file_scope
                        .records()
                        .iter()
                        .find(|r| r.device_id == target)
                        .filter(|_| snapshot.decision_pause.is_some())
                    {
                        assert_eq!(record.device_id, target);
                        assert_eq!(
                            record.proposal.source,
                            desk_diagnose_core::file_scope::DirectoryConsentSource::ModelProposal
                        );
                        break (
                            record.proposal.request_id.clone(),
                            snapshot.file_scope.revision(),
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                };
                assert!(
                    apply_object_context_update(
                        db.clone(),
                        owner,
                        target.into(),
                        &AiAgentObjectContextUpdate {
                            conversation_id: intent.clone(),
                            client_request_id: format!("confirm-selected-directory-{index}"),
                            conversation_target: AiAgentConversationTarget::SelectableDevices,
                            operation: AiAgentObjectContextOperation::DecideDirectory {
                                directory_request_id: id,
                                expected_revision: revision,
                                approve: true
                            },
                        }
                    )
                    .await
                    .unwrap()
                );
            };
            tokio::time::timeout(SCENARIO_TIMEOUT, async {
                tokio::join!(turn, decide_directory);
            })
            .await
            .unwrap();
            // The request ended the turn; the decision resumes it and immediately
            // executes `inspect_files` under `DirectoryScope` without an extra prompt.
            let executor = crate::decision_resume::DecisionResumeExecutor::new(
                db.clone(),
                connections.clone(),
                crate::ai_agent_gate::global_ai_agent_gate(),
            );
            tokio::time::timeout(SCENARIO_TIMEOUT, async {
                let (resume_res, ()) = tokio::join!(
                    executor.scan_once(0),
                    respond_to_selected_desktop(
                        &connections,
                        target,
                        peers.get_mut(target).unwrap(),
                        name,
                        window,
                    ),
                );
                resume_res.unwrap();
            })
            .await
            .unwrap();
            None
        } else {
            if terminal {
                tokio::join!(
                    turn,
                    respond_to_selected_desktop(
                        &connections,
                        target,
                        peers.get_mut(target).unwrap(),
                        "pin_terminal",
                        false
                    )
                );
            } else {
                turn.await;
            }
            let pending = store
                .read_snapshot_for_subject(&run, &actor, storage)
                .await
                .unwrap()
                .unwrap();
            let Some(request) = pending
                .permission_requests
                .iter()
                .rev()
                .find(|request| request.state.can_user_decide())
            else {
                panic!(
                    "{name}: missing permission; tool results: {:?}",
                    pending
                        .messages
                        .iter()
                        .rev()
                        .filter_map(|m| Some((m.tool_call_id.as_deref()?, &m.text)))
                        .take(4)
                        .collect::<Vec<_>>()
                );
            };
            if terminal {
                assert_eq!(request.items[0].tool_name, "read_terminal_output");
                assert!(request.items[0].suggested_max_uses > 1);
                assert!(pending.context_attachments.is_empty());
                assert!(
                    crate::entity::model_egress_receipt::Entity::find()
                        .one(&db)
                        .await
                        .unwrap()
                        .is_none()
                );
            } else {
                assert_eq!(request.selected_device_id(), Some(target));
            }
            if index == 0 || files {
                let item = &request.items[0];
                let uses = if terminal { item.suggested_max_uses } else { 1 };
                let body: PermissionDecisionBody = serde_json::from_value(json!({
                    "conversation":intent, "connection":connection, "requestId":request.request_id, "items":[{
                        "itemId":item.item_id,"decision":"approve","resource_scope":item.resource_scope,
                        "operation_scope":item.operation_scope,"ttl_seconds":60,"max_uses":uses
                    }]
                }))
                .unwrap();
                let decision = decide_permission_on(&db, connections.clone(), web::Json(body))
                    .await
                    .unwrap();
                let response: Value = serde_json::from_slice(
                    &actix_web::body::to_bytes(decision.into_body())
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(response["data"]["state"], "approved", "{response}");
            } else {
                let mut config = crate::approval_model_provider::ApprovalModelConfig {
                    enabled: true,
                    ..Default::default()
                };
                config.gateway.wire_protocol =
                    Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
                config.gateway.model = Some("selected-screen-reviewer".into());
                config.gateway.base_url = Some(format!("http://{reviewer_address}"));
                config.gateway.api_key = Some("test-only-key".into());
                db.config_context()
                    .update::<_, sea_orm::DbErr, _>(|file| {
                        file.approval_gateway = config;
                        Ok(Some(()))
                    })
                    .await
                    .unwrap();
                let now = jiff::Timestamp::now().as_millisecond() as u64;
                crate::agent_approval_store::discover_default_review_roots(&db, 0, 64, now)
                    .await
                    .unwrap();
                let (pending, _) =
                    crate::agent_approval_store::pending_permission_reviews(&db, 0, 64, now)
                        .await
                        .unwrap();
                let subject = pending
                    .into_iter()
                    .find(|review| review.request_id == request.request_id)
                    .expect("discover the selected screenshot for independent review");
                assert_eq!(subject.target_device_id, target);
                let (captured, decided) = tokio::time::timeout(MODEL_IO_TIMEOUT, async {
                    tokio::join!(
                        capture_one_openai_request_with_reply(&reviewer, |body| {
                            concrete_review_reply(body, true)
                        }),
                        crate::approval_dispatch::process_pending_permission_review(
                            db.clone(),
                            connections.clone(),
                            subject
                        ),
                    )
                })
                .await
                .unwrap();
                assert!(decided);
                let review: Value = serde_json::from_slice(&captured).unwrap();
                assert_eq!(review["model"], "selected-screen-reviewer");
            }
            tokio::time::timeout(
                SCENARIO_TIMEOUT,
                respond_to_selected_desktop(
                    &connections,
                    target,
                    peers.get_mut(target).unwrap(),
                    name,
                    window,
                ),
            )
            .await
            .unwrap();
            if terminal {
                tokio::time::timeout(
                    SCENARIO_TIMEOUT,
                    respond_to_selected_desktop(
                        &connections,
                        target,
                        peers.get_mut(target).unwrap(),
                        "release_terminal",
                        false,
                    ),
                )
                .await
                .unwrap();
            }
            Some(request.request_id.clone())
        };
        let expected_answer = if name == "preview_document" {
            "Selected preview complete."
        } else if target == "selected-file-peer" {
            "Second directory listed."
        } else if name == "inspect_spreadsheets" || (!files && index == 1) {
            second_answer
        } else {
            "Selected device read complete."
        };
        let snapshot = tokio::time::timeout(SCENARIO_TIMEOUT, async {
            loop {
                let snapshot = store
                    .read_snapshot_for_subject(&run, &actor, storage)
                    .await
                    .unwrap()
                    .unwrap();
                if (!snapshot.active
                    && latest_committed_answer(&snapshot).as_deref() == Some(expected_answer))
                    || snapshot.terminal_error.is_some()
                {
                    break snapshot;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            latest_committed_answer(&snapshot).as_deref(),
            Some(expected_answer),
            "{:?}",
            snapshot.terminal_error
        );
        if needs_title(target, name) {
            assert_eq!(
                tokio::time::timeout(MODEL_IO_TIMEOUT, titles.recv())
                    .await
                    .unwrap(),
                Some(name),
                "the synthetic title request must finish before sending the next input",
            );
        }
        if name == "preview_document" {
            let now = jiff::Timestamp::now().as_millisecond() as u64;
            assert!(desk_diagnose_core::document_preview::has_device_receipt(
                &snapshot.messages,
                target,
                "preview-on-selected-device",
                2,
                now
            ));
            assert!(!desk_diagnose_core::document_preview::has_device_receipt(
                &snapshot.messages,
                "another-device",
                "preview-on-selected-device",
                2,
                now
            ));
        }
        if index == 1 && !files {
            use desk_diagnose_core::dynamic_run::PermissionDecisionActor;
            assert!(snapshot.permission_decisions.iter().any(|decision| {
                decided_request_id.as_deref() == Some(decision.request_id.as_str())
                    && decision.actor == PermissionDecisionActor::AiApproval
            }));
            let row = crate::entity::agent_session::Entity::find()
                .filter(crate::entity::agent_session::Column::ConversationId.eq(&run))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let saved =
                desk_diagnose_core::session::PersistedAgentSession::decode_json(&row.state_json)
                    .unwrap();
            assert_eq!(
                saved.visual_evidence.last().map(|f| f.device_id.as_str()),
                Some(target)
            );
            let images = crate::agent_image_store::list(&db, &run, &actor, None)
                .await
                .unwrap();
            let [frame] = images.as_slice() else {
                panic!("expected one saved screenshot");
            };
            let (image, pixels) =
                crate::agent_image_store::read(&db, &run, &actor, Some(&frame.evidence_id), None)
                    .await
                    .unwrap();
            assert_eq!(image.frame.device_id, target);
            assert!(image.restore(&pixels).unwrap().has_images());
            // The stored screenshot is registered under a session alias.
            assert_eq!(frame.evidence_id.len(), 26, "{}", frame.evidence_id);
            let references = serde_json::to_value(&saved.ui_references).unwrap();
            assert!(
                references["entries"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .any(|(alias, entry)| alias.starts_with("att")
                        && entry["native_id"] == frame.evidence_id.as_str()),
                "{references}"
            );
        }
    }
    gateway.await.unwrap();
}

#[actix_web::test]
async fn child_directory_resolver_on_signal_preserves_target_and_privacy_codes() {
    use desk_agent_protocol::{
        AgentError, AgentErrorKind, ContextKind, computer_use::FileDirectoryResolveParams,
        remote_tool::*,
    };
    use desk_signal_facade::{model::os::OperationSystemEnum, service::RemoteToolObserver};
    use desk_utils::error::DeskErrorCode;
    let connections = SharedConnectionMap::new_oss();
    let id = "signal-directory-test";
    let mut peer = register_request_device(&connections, id, id, OperationSystemEnum::Mac)
        .await
        .into_body();
    let target = FileDirectoryResolveParams::Child {
        parent: ObjectRef {
            token: "owner-parent".into(),
            snapshot_id: "snapshot".into(),
            object_kind: ObjectKind::Directory,
            expires_at: String::new(),
        },
        parent_path: "/Users/example".into(),
        name: "Documents".into(),
    };
    let connection = format!("live-{id}");
    for (kind, code) in [
        (
            AgentErrorKind::Timeout,
            DeskErrorCode::MAC_PRIVACY_PROMPT_PENDING,
        ),
        (
            AgentErrorKind::PermissionDenied,
            DeskErrorCode::MAC_PRIVACY_ACCESS_DENIED,
        ),
    ] {
        let call = crate::remote_tool_edge::directory::resolve_candidate(
            &connections,
            &connection,
            "owner",
            id,
            &target,
        );
        let device = async {
            let frame = receive_device_frame_from(&mut peer).await;
            let request: RemoteToolRequest = frame.get_data().unwrap();
            assert_eq!(request.envelope.target.device_id, id);
            assert_eq!(
                request.envelope.operation.input.kind,
                ContextKind::FileDirectoryResolve(target.clone())
            );
            let source = connections
                .read()
                .await
                .current_oss_server(id)
                .unwrap()
                .clone();
            let output = RemoteToolResponse::Error(RemoteToolResponseError {
                request_id: request.request_id,
                error: AgentError {
                    kind,
                    message: "protected directory".into(),
                    error_code: Some(code.code()),
                    safe_for_model: false,
                    retryable: false,
                },
            });
            let response = SignalingModel::new(
                "directory-error",
                SignalingType::RemoteToolOutputUpdated,
                None,
                None,
                Some(serde_json::to_value(output).unwrap()),
                None,
            );
            crate::remote_tool_edge::SignalRemoteToolObserver::new(
                crate::remote_tool_edge::global_remote_tool_pending(),
            )
            .on_remote_tool_response(&source, &response)
            .await;
        };
        let (result, ()) = tokio::join!(call, device);
        let error = result.unwrap_err();
        assert_eq!((error.kind, error.error_code), (kind, Some(code.code())));
    }
}

async fn respond_to_selected_desktop(
    connections: &SharedConnectionMap,
    target: &str,
    peer: &mut actix_web::body::BoxBody,
    name: &str,
    window: bool,
) {
    use desk_agent_protocol::{
        AgentOutcome, ContextKind, ImageFormat, OperationOutput, ReadContextOutput,
        ScreenCaptureOutput, computer_use::*, remote_tool::*,
    };
    use desk_signal_facade::service::RemoteToolObserver;
    let frame = receive_device_frame_from(peer).await;
    assert_eq!(frame.signaling_type, SignalingType::InvokeRemoteTool);
    let read: RemoteToolRequest = frame.get_data().unwrap();
    assert_eq!(read.envelope.target.device_id, target);
    let window_ref = || ObjectRef {
        token: "fixture-window".into(),
        snapshot_id: "fixture-window-snapshot".into(),
        object_kind: ObjectKind::Window,
        expires_at: String::new(),
    };
    let mut document_preview = None;
    let (value, image) = if name == "pin_terminal" {
        let ContextKind::TerminalOutputSelection(TerminalOutputSelection::Pin {
            reference,
            selection_id,
        }) = read.envelope.operation.input.kind
        else {
            panic!("expected metadata-only terminal pin")
        };
        assert_eq!(reference.token, "selected-terminal-reference");
        assert_eq!(
            read.envelope.caller.caller_type,
            desk_agent_protocol::CallerType::Human
        );
        (
            ReadContextOutput::TerminalOutputSelected(selection_id),
            None,
        )
    } else if name == "release_terminal" {
        let ContextKind::TerminalOutputSelection(TerminalOutputSelection::Release { selection_id }) =
            read.envelope.operation.input.kind
        else {
            panic!("expected terminal release")
        };
        (
            ReadContextOutput::TerminalOutputSelected(selection_id),
            None,
        )
    } else if name == "resolve_directory" {
        let ContextKind::FileDirectoryResolve(input) = read.envelope.operation.input.kind else {
            panic!("expected metadata-only directory resolution")
        };
        let desk_agent_protocol::computer_use::FileDirectoryResolveParams::Path { path } = input
        else {
            panic!("expected directory path")
        };
        assert_eq!(path, "/fixture-folder");
        (
            ReadContextOutput::FileDirectoryResolve(FileDirectoryResolveOutput {
                canonical_path: path,
                directory: ObjectRef {
                    token: "fixture-directory-token".into(),
                    snapshot_id: "fixture-directory-snapshot".into(),
                    object_kind: ObjectKind::Directory,
                    expires_at: String::new(),
                },
                verified_files: Vec::new(),
            }),
            None,
        )
    } else if name == "inspect_files" {
        let ContextKind::FileMetadataInspect(input) = read.envelope.operation.input.kind else {
            panic!("expected directory metadata request")
        };
        let [root] = input.roots.as_slice() else {
            panic!("expected exact directory root")
        };
        assert_eq!(root.token, "fixture-directory-token");
        (
            ReadContextOutput::FileMetadataInspect(FileMetadataInspectOutput {
                snapshot_id: root.snapshot_id.clone(),
                entries: vec![FileMetadataProjection {
                    object_ref: root.clone(),
                    display_name: "fixture-folder".into(),
                    is_directory: true,
                    byte_len: None,
                    modified_at: None,
                }],
                directory_entries: [
                    ("selected.xlsx", selected_workbook_reference()),
                    ("notes.txt", selected_preview_file_reference()),
                ]
                .into_iter()
                .map(|(name, file)| DirectoryEntryProjection {
                    exact_name: Some(name.into()),
                    relative_path: None,
                    object_ref: Some(file),
                    parent_snapshot_id: root.snapshot_id.clone(),
                    display_name: name.into(),
                    is_directory: false,
                    byte_len: Some(128),
                    modified_at: None,
                })
                .collect(),
                truncated: false,
                pagination_id: None,
                pagination_consistency: None,
                next_cursor: None,
            }),
            None,
        )
    } else if name == "inspect_spreadsheets" {
        let ContextKind::SpreadsheetFileInspect(input) = read.envelope.operation.input.kind else {
            panic!("expected file-based workbook read")
        };
        assert_eq!(input.files, vec![selected_workbook_reference()]);
        (
            ReadContextOutput::SpreadsheetFileInspect(SpreadsheetFileInspectOutput {
                snapshot_id: "workbook-snapshot".into(),
                truncated: false,
                workbooks: vec![SpreadsheetWorkbookProjection {
                    display_name: "selected.xlsx".into(),
                    format: "xlsx".into(),
                    byte_len: 128,
                    sha256: "a".repeat(64),
                    unsupported_features: vec![],
                    sheets: vec![SpreadsheetSheetProjection {
                        name: "selected-workbook-data".into(),
                        observed_rows: 0,
                        observed_columns: 0,
                        cells: vec![],
                        truncated: false,
                    }],
                }],
            }),
            None,
        )
    } else if name == "preview_document" {
        use desk_agent_protocol::document_conversion::*;
        let ContextKind::DocumentPreview(input) = read.envelope.operation.input.kind else {
            panic!("expected exact preview source")
        };
        assert_eq!(input.file, selected_preview_file_reference());
        assert_ne!(input.conversation_id, "selected:server_resolved");
        let descriptor = DocumentPreviewOutput {
            preview_id: "preview-on-selected-device".into(),
            source_digest_sha256: "a".repeat(64),
            page_count: 2,
            template_version: "test".into(),
            font_set_sha256: "b".repeat(64),
            engine: "typst".into(),
            warnings: vec![],
            first_page: None,
        };
        document_preview = Some(DocumentPreviewFrame {
            descriptor: descriptor.clone(), page: DocumentPreviewPageDescriptor { preview_id: descriptor.preview_id.clone(), page: 1, page_count: 2, width: 1, height: 1, pixels_per_point_milli: 1000 },
            preview_data_url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jOioAAAAASUVORK5CYII=".into(),
        });
        (ReadContextOutput::DocumentPreview(descriptor), None)
    } else if name == "inspect_live_document" {
        let ContextKind::DocumentLiveInspect(input) = read.envelope.operation.input.kind else {
            panic!("expected the selected Pages document");
        };
        let original = input.target.expect("exact Pages reference");
        assert_eq!(original.token, "selected-live-pages");
        assert_eq!(original.snapshot_id, "selected-live-snapshot");
        (
            ReadContextOutput::DocumentLiveInspect(LiveDocumentInspectOutput {
                snapshot_id: original.snapshot_id.clone(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::IworkPages,
                    version: desk_diagnose_core::ai_agent::IWORK_ADAPTER_VERSION.into(),
                },
                projection: LiveDocumentProjection::Document {
                    document: original,
                    body_text: "selected-live-document-content".into(),
                    body_sha256: "a".repeat(64),
                },
                batch_source: None,
            }),
            None,
        )
    } else if name == "read_terminal_output" {
        let ContextKind::TerminalOutputInspect(input) = read.envelope.operation.input.kind else {
            panic!("expected original terminal snapshot");
        };
        let [root] = input.roots.as_slice() else {
            panic!("expected one terminal snapshot")
        };
        assert_eq!(root.token, "selected-terminal-reference");
        (
            ReadContextOutput::TerminalOutputInspect(TerminalOutputInspectOutput {
                entries: vec![TerminalOutputProjection {
                    snapshot_id: root.snapshot_id.clone(),
                    display_summary: "Selected terminal".into(),
                    content: "selected-terminal-marker".into(),
                    redaction_count: 0,
                    recent_tail: true,
                    source_truncated: false,
                    read_truncated: false,
                    truncated: false,
                }],
                truncated: false,
            }),
            None,
        )
    } else if name == "read_current_screen" {
        let expected = window.then(window_ref);
        assert!(
            matches!(read.envelope.operation.input.kind, ContextKind::ScreenCaptureCurrent(ref params) if params.window == expected)
        );
        let base64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jOioAAAAASUVORK5CYII=";
        (
            ReadContextOutput::ScreenCaptureCurrent(ScreenCaptureOutput {
                display: "fixture-display".into(),
                format: ImageFormat::Png,
                width: 1,
                height: 1,
                dpi_x: 96,
                dpi_y: 96,
                frame_observation: None,
                window: expected,
                window_geometry: None,
                image: vec![],
                truncated: false,
            }),
            Some(RemoteToolImage {
                data_url: format!("data:image/png;base64,{base64}"),
                media_type: "image/png".into(),
                width: 1,
                height: 1,
                decoded_bytes: 68,
            }),
        )
    } else if window {
        assert!(matches!(
            read.envelope.operation.input.kind,
            ContextKind::DesktopUiInspect(_)
        ));
        (
            ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                retirements: vec![],
                application_token: None,
                wait: None,
                snapshot_id: "fixture-window-snapshot".into(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "1".into(),
                },
                nodes: vec![],
                application_state: None,
                focus_node: None,
                context_ancestors: Vec::new(),
                context_edges: Vec::new(),
                owner_selectable_windows: vec![UiWindowProjection {
                    object_ref: window_ref(),
                    title: Some("Fixture Calendar window".into()),
                }],
                truncated: false,
            }),
            None,
        )
    } else {
        assert!(matches!(
            read.envelope.operation.input.kind,
            ContextKind::DesktopSessionInspect(_)
        ));
        (
            ReadContextOutput::DesktopSessionInspect(DesktopSessionInspectOutput {
                session: ObjectRef {
                    token: "fixture-session".into(),
                    snapshot_id: "fixture-snapshot".into(),
                    object_kind: ObjectKind::DesktopSession,
                    expires_at: String::new(),
                },
                os: "macos".into(),
                interactive_session_incarnation: "fixture-desktop".into(),
                active_application: None,
                active_application_name: None,
                displays: vec![ScreenCaptureDisplay {
                    display: "fixture-display".into(),
                    name: "Fixture display".into(),
                    width: 1024,
                    height: 768,
                    x: 0,
                    y: 0,
                }],
                display_list_error: None,
            }),
            None,
        )
    };
    let result = RemoteToolOutput {
        outcome: AgentOutcome::Ok(OperationOutput::ReadContext(value)),
        image,
        document_preview,
        document_preview_page: None,
    };
    let source = connections
        .read()
        .await
        .current_oss_server(target)
        .unwrap()
        .clone();
    let observer = crate::remote_tool_edge::SignalRemoteToolObserver::new(
        crate::remote_tool_edge::global_remote_tool_pending(),
    );
    for chunk in desk_diagnose_core::chunk::chunk_bytes(
        &read.request_id,
        &serde_json::to_vec(&result).unwrap(),
        256,
    ) {
        let response = SignalingModel::new(
            "selected-desktop-result",
            SignalingType::RemoteToolOutputUpdated,
            None,
            None,
            Some(serde_json::to_value(RemoteToolResponse::Chunk(chunk)).unwrap()),
            None,
        );
        observer.on_remote_tool_response(&source, &response).await;
    }
}

fn selected_workbook_reference() -> desk_agent_protocol::computer_use::ObjectRef {
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};
    ObjectRef {
        token: "workbook-on-selected-device".into(),
        snapshot_id: "selected-workbook".into(),
        object_kind: ObjectKind::File,
        expires_at: "2099-01-01T00:00:00Z".into(),
    }
}

fn selected_preview_file_reference() -> desk_agent_protocol::computer_use::ObjectRef {
    desk_agent_protocol::computer_use::ObjectRef {
        token: "notes-on-selected-device".into(),
        snapshot_id: "selected-preview-source".into(),
        ..selected_workbook_reference()
    }
}

async fn receive_device_frame(peer: actix_web::HttpResponse) -> SignalingModel {
    receive_device_frame_from(&mut peer.into_body()).await
}

async fn receive_device_frame_from(peer: &mut actix_web::body::BoxBody) -> SignalingModel {
    use actix_http::ws::{Codec, Frame};
    use actix_web::body::MessageBody;
    use tokio_util::codec::Decoder;

    let mut body = std::pin::pin!(peer);
    let mut codec = Codec::new().client_mode();
    let mut buffer = bytes::BytesMut::new();
    loop {
        let chunk = std::future::poll_fn(|cx| body.as_mut().poll_next(cx))
            .await
            .unwrap()
            .unwrap();
        buffer.extend_from_slice(&chunk);
        if let Some(Frame::Text(text)) = codec.decode(&mut buffer).unwrap() {
            return serde_json::from_slice::<SignalingModel>(&text).unwrap();
        }
    }
}

fn assert_targetless_web_tools(request: &serde_json::Value, approved: bool) {
    use desk_diagnose_core::subagent::tools;
    let names = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        !names.contains(desk_diagnose_core::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME),
        "{names:?}"
    );
    assert_eq!(
        names.contains(desk_diagnose_core::web_research::WEB_FETCH_TOOL_NAME),
        approved,
        "{names:?}"
    );
    assert!(!names.contains(tools::CREATE), "{names:?}");
    assert!(!names.contains(tools::UPDATE_TASK), "{names:?}");
    assert!(
        names.iter().all(|name| matches!(
            *name,
            "describe_tools"
                | desk_diagnose_core::owner_question::TOOL
                | "load_skill"
                | "fetch_public_web_page"
                | "read_conversation_attachment"
                | "search_memories"
                | "search_conversations"
                | "read_conversation"
                | "read_memory_history"
                | "read_memory_source"
                | "manage_memories"
                | "request_goal"
                | "control_goal"
                | desk_diagnose_core::schedule::proposal::REQUEST_SCHEDULE
                | desk_diagnose_core::schedule::management_tools::LIST
                | desk_diagnose_core::schedule::management_tools::CANCEL
                | desk_diagnose_core::skills::authoring::PROPOSE_TOOL
                | desk_diagnose_core::skills::authoring::REMOVE_TOOL
        ) || tools::effect(name).is_some()),
        "{names:?}"
    );
}

#[actix_web::test]
async fn targetless_web_decision_resumes_the_original_model_turn_without_a_host() {
    use crate::controller::ai_agent_session::{PermissionDecisionBody, decide_permission_on};
    use actix_web::body::to_bytes;
    use serde_json::{Value, json};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("targetless-web-fixture".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let gateway = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert_targetless_web_tools(&request, false);
            super::permission_object::tool_reply(
                "describe_tools",
                json!({"tool_names":["fetch_public_web_page"]}),
            )
        })
        .await;
        // The loaded tool is called directly and pauses for its own approval.
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert_targetless_web_tools(&request, true);
            memory_sse(json!({"tool_calls":[{"index":0,"id":"request-web-read","type":"function","function":{
                "name":"fetch_public_web_page",
                "arguments":json!({"url":"https://docs.example.invalid/guide"}).to_string(),
            }}]}), "tool_calls")
        }).await;
        // Once approved, the server fetches the page itself; the model's next
        // request already carries the paused call's result.
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            assert_targetless_web_tools(&request, true);
            assert!(
                request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| {
                        message["role"] == "tool" && message["tool_call_id"] == "request-web-read"
                    })
            );
            memory_sse(
                json!({"content":"The original web request resumed."}),
                "stop",
            )
        })
        .await;
    });
    let connections = web::Data::new(SharedConnectionMap::new());
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let actor = owner.to_string();
    let intent = "targetless-web-session";
    tokio::time::timeout(
        SCENARIO_TIMEOUT,
        run_turn(
            connections.clone(),
            db.clone(),
            "targetless-web-input".into(),
            "owner-browser".into(),
            String::new(),
            owner,
            String::new(),
            AiAgentAsk {
                question: "Read the public guide".into(),
                client_message_id: "targetless-web-input".into(),
                conversation_id: Some(intent.into()),
                client_timezone: "UTC".into(),
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let run = derive_agent_conversation_key(&actor, AgentConversationScope::Personal, intent);
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    let pending = sessions
        .read_snapshot_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .unwrap();
    let [request] = pending.permission_requests.as_slice() else {
        panic!(
            "expected one web permission request, got {:?}",
            pending
                .messages
                .iter()
                .filter(|message| message.role == desk_diagnose_core::chat::ChatRole::Tool)
                .map(|message| &message.text)
                .collect::<Vec<_>>()
        )
    };
    let [item] = request.items.as_slice() else {
        panic!("expected one permission item")
    };
    let body: PermissionDecisionBody = serde_json::from_value(json!({
        "conversation":intent, "requestId":request.request_id,
        "items":[{"itemId":item.item_id,"decision":"approve","resource_scope":item.resource_scope,
            "operation_scope":item.operation_scope,"ttl_seconds":60,"max_uses":1}],
    }))
    .unwrap();
    let response = decide_permission_on(&db, connections, web::Json(body))
        .await
        .unwrap();
    let response: Value =
        serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
    assert_eq!(response["data"]["state"], "approved", "{response}");
    match tokio::time::timeout(MODEL_IO_TIMEOUT, gateway).await {
        Ok(result) => result.unwrap(),
        Err(_) => {
            let snapshot = sessions
                .read_snapshot_for_subject(&run, &actor, "")
                .await
                .unwrap()
                .unwrap();
            let dispatches = crate::entity::agent_capability_dispatch_outbox::Entity::find()
                .all(&db)
                .await
                .unwrap();
            panic!(
                "web resume did not finish model I/O, terminal error {:?}, {} dispatches",
                snapshot.terminal_error,
                dispatches.len()
            );
        }
    }
    let final_snapshot = tokio::time::timeout(SCENARIO_TIMEOUT, async {
        loop {
            let snapshot = sessions
                .read_snapshot_for_subject(&run, &actor, "")
                .await
                .unwrap()
                .unwrap();
            if latest_committed_answer(&snapshot).is_some() {
                break snapshot;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        latest_committed_answer(&final_snapshot).as_deref(),
        Some("The original web request resumed.")
    );
    assert_eq!(final_snapshot.input_revision, pending.input_revision);
    let dispatches = crate::entity::agent_capability_dispatch_outbox::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let [dispatch] = dispatches.as_slice() else {
        panic!("expected one central web dispatch")
    };
    let payload: crate::capability_grant_store::CapabilityDispatchPayload =
        serde_json::from_str(&dispatch.payload_json).unwrap();
    assert_eq!(payload.tool_name, "fetch_public_web_page");
    assert_eq!(payload.input_revision, pending.input_revision);
    let grant = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
        .list_for_subject(&run, &actor, "")
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(payload.source.grant_id(), Some(grant.grant_id.as_str()));
    assert!(grant.target_device_id.is_empty());
}

#[actix_web::test]
async fn actual_owner_turn_commits_memory_without_hidden_model_calls_and_answers_after_the_tool() {
    owner_memory_turn(false, "device").await;
}

#[actix_web::test]
async fn personal_input_writes_memory_only_for_the_selected_device() {
    use crate::entity::{agent_memory, agent_memory_source, agent_origin};
    use desk_agent_protocol::ai_agent::user_instructions::AgentDataSettingsUpdate;
    use sea_orm::{ColumnTrait, QueryFilter};
    use serde_json::{Value, json};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    for id in ["selected-a", "selected-b", "outside-c"] {
        crate::device_code_store::get_or_create(&db, id)
            .await
            .unwrap();
    }
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("selected-memory-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let settings = crate::agent_data_config::settings(&db).await;
    crate::agent_data_config::update_settings(
        &db,
        &AgentDataSettingsUpdate {
            expected_revision: settings.revision,
            automatic_memory_enabled: true,
            model_history_search_enabled: settings.model_history_search_enabled,
            explanation_version: settings.explanation_version,
        },
    )
    .await
    .unwrap();
    let content = "Release commands use the slim runner";
    let gateway = actix_web::rt::spawn(async move {
        for (index, reference, expected) in [
            (0, "outside-c", "source_out_of_scope"),
            (1, "selected-b", "committed"),
        ] {
            let tool_id = format!("write-selected-{index}");
            capture_request_with_tool_or_describe(&listener, "manage_memories", |_| {
                memory_sse(json!({"tool_calls":[{"index":0,"id":tool_id,"type":"function","function":{
                    "name":"manage_memories","arguments":json!({
                        "operation":"remember","scope":"current_device","target_ref":reference,"summary":"Release slim runner","content":content,
                    }).to_string()
                }}]}), "tool_calls")
            }).await;
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let tool = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| message["tool_call_id"] == tool_id)
                    .unwrap_or_else(|| {
                        panic!("{tool_id} should receive feedback: {}", request["messages"])
                    });
                let result: Value =
                    serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["reason"], expected);
                memory_sse(json!({"content":"finished writing"}), "stop")
            })
            .await;
            if index == 0 {
                capture_one_openai_request_with_reply(&listener, |body| {
                    let request: Value = serde_json::from_slice(body).unwrap();
                    assert!(
                        request["messages"][0]["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("Create a short conversation title"))
                    );
                    memory_sse(json!({"content":r#"{"title":"Device memories"}"#}), "stop")
                })
                .await;
            }
        }
        for expected in [true, false] {
            capture_one_openai_request_with_reply(&listener, |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let found = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .filter_map(|message| {
                        serde_json::from_str::<Value>(message["content"].as_str()?).ok()
                    })
                    .any(|message| {
                        message["memories"].as_array().is_some_and(|memories| {
                            memories.iter().any(|entry| {
                                entry["summary"] == "Release slim runner"
                                    && entry.get("content").is_none()
                            })
                        })
                    });
                assert_eq!(found, expected);
                memory_sse(json!({"content":"finished recalling"}), "stop")
            })
            .await;
        }
    });
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    for (index, targets) in [
        vec!["selected-a", "selected-b"],
        vec!["selected-a", "selected-b"],
        vec!["selected-b"],
        vec!["selected-a"],
    ]
    .into_iter()
    .enumerate()
    {
        let ask = AiAgentAsk {
            client_timezone: "UTC".into(),
            question: if index < 2 {
                "Remember this device's release configuration"
            } else {
                "Recall this device's release configuration"
            }
            .into(),
            client_message_id: format!("memory-selected-input-{index}"),
            conversation_id: Some("selected-memory-conversation".into()),
            target_refs: targets.into_iter().map(String::from).collect(),
            ..Default::default()
        };
        tokio::time::timeout(
            SCENARIO_TIMEOUT,
            run_turn_inner(
                connections.clone(),
                db.clone(),
                format!("selected-memory-request-{index}"),
                "owner-browser".into(),
                String::new(),
                crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                String::new(),
                ask,
                None,
            ),
        )
        .await
        .unwrap();
    }
    gateway.await.unwrap();
    let instance = crate::config::ConfigConnection::config_read(&db)
        .await
        .metadata
        .instance
        .clone();
    let target = crate::agent_data_store::source_device_ref(&instance, "selected-b");
    let memories = agent_memory::Entity::find().all(&db).await.unwrap();
    let [memory] = memories.as_slice() else {
        panic!("expected exactly one device memory");
    };
    assert_eq!(memory.device_ref, target);
    assert_eq!(memory.scope_key, format!("device:{target}"));
    assert_eq!(memory.body, content);
    let evidence = agent_memory_source::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(evidence.source_device_json.is_none());
    let origin = agent_origin::Entity::find()
        .filter(agent_origin::Column::Id.eq(evidence.origin_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(origin.device_ref.is_empty());
}

#[actix_web::test]
async fn actual_owner_turn_updates_observed_memory_and_refreshes_context_before_answering() {
    owner_memory_turn(true, "device").await;
}

#[actix_web::test]
async fn targetless_owner_turn_writes_and_recalls_personal_memory() {
    owner_memory_turn(false, "").await;
}

async fn owner_memory_turn(update: bool, device_id: &'static str) {
    use crate::entity::agent_memory;
    use desk_agent_protocol::ai_agent::user_instructions::AgentDataSettingsUpdate;
    use serde_json::{Value, json};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    let mut model_config = crate::model_provider::ModelProviderConfig {
        wire_protocol: Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions),
        model: Some("fake-model".into()),
        base_url: Some(format!("http://{address}")),
        api_key: Some("test-only-key".into()),
        max_context_bytes: Some(131_072),
        ..Default::default()
    };
    crate::model_provider::save(&db, model_config.clone())
        .await
        .unwrap();
    let settings = crate::agent_data_config::settings(&db).await;
    crate::agent_data_config::update_settings(
        &db,
        &AgentDataSettingsUpdate {
            expected_revision: settings.revision,
            automatic_memory_enabled: true,
            model_history_search_enabled: settings.model_history_search_enabled,

            explanation_version: settings.explanation_version,
        },
    )
    .await
    .unwrap();
    let target = if update {
        Some(crate::agent_data_store::tests::seed_personal_memory(&db, "update-owner").await)
    } else {
        None
    };
    let (arrived, ready) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let gateway = actix_web::rt::spawn(async move {
        let mut captured = Vec::new();
        if let Some(target) = &target {
            let read_request = capture_request_with_tool_or_describe(&listener, "read_memories", |request| {
                let alias = {
                    let messages = &request["messages"];
                    assert!(!messages.to_string().contains(target), "the wire shows the alias, not the native id");
                    messages.as_array().unwrap().iter()
                        .filter_map(|message| serde_json::from_str::<Value>(message["content"].as_str()?).ok())
                        .find_map(|content| content["memories"].as_array().filter(|memories| memories.len() == 1)
                            .and_then(|memories| memories[0]["memory_id"].as_str().map(str::to_owned)))
                        .filter(|alias| alias.starts_with("mem"))
                        .expect("the update target is observed as a current-memory alias")
                };
                assert!(
                    request["messages"].as_array().unwrap().iter()
                        .filter_map(|message| serde_json::from_str::<Value>(message["content"].as_str()?).ok())
                        .find_map(|content| content["memories"].as_array().filter(|memories| memories.len() == 1).cloned())
                        .is_some_and(|memories| memories[0]["summary"].is_string() && memories[0].get("content").is_none())
                );
                memory_sse(json!({"tool_calls":[{"index":0,"id":"owner-memory-read","type":"function","function":{
                    "name":"read_memories","arguments":json!({"memory_ids":[alias]}).to_string()}}]}), "tool_calls")
            }).await;
            captured.push(read_request);
        }
        let first = capture_request_with_tool_or_describe(&listener, "manage_memories", |request| {
            let mut arguments = json!({"operation":"remember","summary":"Owner concise Chinese reply preference","content":"The owner prefers concise Chinese replies"});
            if target.is_some() {
                let read_tool = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| {
                        message["role"] == "tool" && message["tool_call_id"] == "owner-memory-read"
                    })
                    .expect("read_memories result must precede update");
                let read_result: Value =
                    serde_json::from_str(read_tool["content"].as_str().unwrap()).unwrap();
                let alias = read_result["memories"][0]["memory_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                arguments["operation"] = json!("update");
                arguments["memory_id"] = json!(alias);
                arguments["expected_revision"] = json!(1);
            }
            memory_sse(json!({"tool_calls":[{"index":0,"id":"owner-memory-write","type":"function","function":{
                "name":"manage_memories","arguments":arguments.to_string()}}]}), "tool_calls")
        }).await;
        captured.push(first);
        let final_request = capture_one_openai_request_with_reply_paused(
            &listener,
            |body| {
                let request: Value = serde_json::from_slice(body).unwrap();
                let tool = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|message| {
                        message["role"] == "tool" && message["tool_call_id"] == "owner-memory-write"
                    })
                    .expect("ordinary tool feedback expected, no extraction call");
                let result: Value =
                    serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["outcome"], "applied");
                assert_eq!(result["reason"], "committed");
                assert!(result["memory"]["memory_id"].is_string());
                assert_eq!(result["memory"].as_object().unwrap().len(), 2);
                memory_sse(json!({"content":"memory-answer"}), "stop")
            },
            Some((arrived, resume)),
        )
        .await;
        captured.push(final_request);
        captured
    });
    let ask = AiAgentAsk {
        client_timezone: "UTC".into(),
        question: "Always use concise Chinese replies".into(),
        client_message_id: "memory-owner-input".into(),
        conversation_id: Some(
            if update {
                "memory-update-entry"
            } else {
                "memory-entry"
            }
            .into(),
        ),
        ..Default::default()
    };
    let host_connection = if device_id.is_empty() {
        ""
    } else {
        "offline-host"
    };
    let session_key = |client_intent| {
        if device_id.is_empty() {
            derive_agent_conversation_key("1", AgentConversationScope::Personal, client_intent)
        } else {
            derive_conversation_key("1", device_id, Some(client_intent), "unused")
        }
    };
    let connections = web::Data::new(SharedConnectionMap::new());
    let running_db = db.clone();
    let running_connections = connections.clone();
    let running_ask = ask.clone();
    let running = actix_web::rt::spawn(async move {
        run_turn_inner(
            running_connections,
            running_db,
            "memory-transport".into(),
            "controller".into(),
            host_connection.into(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            device_id.into(),
            running_ask,
            None,
        )
        .await;
    });
    tokio::time::timeout(MODEL_IO_TIMEOUT, ready)
        .await
        .unwrap()
        .unwrap();
    let memories = agent_memory::Entity::find().all(&db).await.unwrap();
    assert_eq!(memories.len(), 1);
    assert_eq!(memories[0].scope_key, "personal");
    assert!(memories[0].device_ref.is_empty());
    assert_eq!(
        memories[0].body,
        "The owner prefers concise Chinese replies"
    );
    let commits = crate::entity::agent_memory_commit::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert_eq!(commits.len(), 1);
    assert_eq!(memories[0].revision, if update { 2 } else { 1 });
    assert_eq!(
        crate::entity::model_egress_receipt::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len(),
        if update { 5 } else { 3 }
    );
    release.send(()).unwrap();
    tokio::time::timeout(SCENARIO_TIMEOUT, running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gateway.await.unwrap().len(), if update { 3 } else { 2 });
    let run_id = session_key(if update {
        "memory-update-entry"
    } else {
        "memory-entry"
    });
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    assert!(
        snapshot.terminal_error.is_none(),
        "{:?}",
        snapshot.terminal_error
    );
    assert_eq!(
        latest_committed_answer(&snapshot).as_deref(),
        Some("memory-answer")
    );
    let before = crate::entity::agent_memory_revision::Entity::find()
        .all(&db)
        .await
        .unwrap();
    run_turn_inner(
        connections.clone(),
        db.clone(),
        "memory-retry".into(),
        "controller".into(),
        host_connection.into(),
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        device_id.into(),
        ask,
        None,
    )
    .await;
    assert_eq!(
        crate::entity::agent_memory_revision::Entity::find()
            .all(&db)
            .await
            .unwrap(),
        before
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    model_config.base_url = Some(format!("http://{}", listener.local_addr().unwrap()));
    crate::model_provider::save(&db, model_config)
        .await
        .unwrap();
    let recall_gateway = actix_web::rt::spawn(async move {
        capture_request_with_tool_or_describe(&listener, "search_memories", |request| {
            assert!(request["messages"].as_array().unwrap().iter().any(|message|
                message["role"] == "user" && message["content"].as_str().is_some_and(|text|
                    text.contains("Owner concise Chinese reply preference")
                        && !text.contains("The owner prefers concise Chinese replies"))),
                "a new conversation must receive the saved memory summary, not its body or write receipt");
            memory_sse(json!({"tool_calls":[{"index":0,"id":"recall-memory","type":"function","function":{
                "name":"search_memories","arguments":json!({"queries":["Chinese"],"limit":5}).to_string()}}]}), "tool_calls")
        }).await;
        capture_one_openai_request_with_reply(&listener, |body| {
            let request: Value = serde_json::from_slice(body).unwrap();
            let tool = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| {
                    message["role"] == "tool" && message["tool_call_id"] == "recall-memory"
                })
                .unwrap();
            let content = tool["content"].as_str().unwrap();
            let result: Value = serde_json::from_str(content)
                .unwrap_or_else(|error| panic!("invalid search result: {error}: {content}"));
            assert_eq!(result["memories"].as_array().unwrap().len(), 1);
            assert_eq!(
                result["memories"][0]["content"],
                "The owner prefers concise Chinese replies"
            );
            memory_sse(json!({"content":"memory-recalled"}), "stop")
        })
        .await;
    });
    let outcome = compose_turn(
        connections,
        db.clone(),
        "recall-transport".into(),
        "controller".into(),
        host_connection.into(),
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        device_id.into(),
        AiAgentAsk {
            client_timezone: "UTC".into(),
            question: "What did I ask you to remember?".into(),
            client_message_id: "recall-owner-input".into(),
            conversation_id: Some("memory-recall-entry".into()),
            ..Default::default()
        },
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let recalled = sessions
        .read_snapshot(&session_key("memory-recall-entry"))
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("recall session missing after {outcome:?}"));
    assert!(
        recalled.terminal_error.is_none(),
        "{:?}",
        recalled.terminal_error
    );
    assert_eq!(
        latest_committed_answer(&recalled).as_deref(),
        Some("memory-recalled")
    );
    tokio::time::timeout(SCENARIO_TIMEOUT, recall_gateway)
        .await
        .unwrap()
        .unwrap();
    db.close().await.unwrap();
}

/// The tool names a model request offers.
pub(super) fn tool_names(request: &serde_json::Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn memory_sse(delta: serde_json::Value, reason: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices":[{"delta":delta,"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":reason}],"usage":{"prompt_tokens":5,"completion_tokens":2}})
    )
}

#[actix_web::test]
async fn production_input_entry_freezes_objects_and_rejects_changed_retry_without_model_io() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let capture = actix_web::rt::spawn(capture_one_openai_request(listener));
    let config = crate::model_provider::ModelProviderConfig {
        wire_protocol: Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions),
        model: Some("fake-model".into()),
        base_url: Some(format!("http://{address}")),
        api_key: Some("test-only-key".into()),
        max_context_bytes: Some(131_072),
        runtime_max_output_tokens: 128_000,
        ..Default::default()
    };
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(&db, config).await.unwrap();
    let client_id = "input-entry";
    let run_id = derive_conversation_key("1", "device", Some(client_id), "unused");
    let update = AiAgentObjectContextUpdate {
        conversation_target: desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
        conversation_id: client_id.into(),
        client_request_id: "original-object".into(),
        operation: AiAgentObjectContextOperation::AttachWindow {
            object_ref: ObjectRef {
                token: "opaque-original-window".into(),
                snapshot_id: "worker".into(),
                object_kind: ObjectKind::Window,
                expires_at: desk_utils::datetime::rfc3339(
                    jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
                ),
            },
            display_summary: "Selected window".into(),
        },
    };
    apply_object_context_update(
        db.clone(),
        crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
        "device".into(),
        &update,
    )
    .await
    .unwrap();
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some(client_id.into()), AgentSessionSurface::AiAgent);
    let before = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    let selected = before.context_attachments[0].clone();
    let ask = AiAgentAsk {
        client_timezone: "UTC".into(),
        temporary_conversation: None,
        question: "original requirement".into(),
        client_message_id: "original-message".into(),
        conversation_id: Some(client_id.into()),
        selected_attachment_ids: vec![selected.attachment_id.clone()],
        ..Default::default()
    };
    let connections = web::Data::new(SharedConnectionMap::new());
    tokio::time::timeout(
        SCENARIO_TIMEOUT,
        run_turn_inner(
            connections.clone(),
            db.clone(),
            "transport".into(),
            "controller".into(),
            "offline-host".into(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            "device".into(),
            ask.clone(),
            None,
        ),
    )
    .await
    .unwrap();
    let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    assert_eq!(snapshot.input_revision, 1);
    assert_eq!(snapshot.handled_input_seq, 1, "{snapshot:?}");
    assert_eq!(
        latest_committed_answer(&snapshot).as_deref(),
        Some("captured-ok")
    );
    let body = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("original requirement"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["max_tokens"],
        128_000
    );
    assert!(!body.contains("opaque-original-window"));
    let events = SignalAgentRunEventStore::new(db.clone());
    let frozen = events
        .original_read_context(
            InputSubject {
                run_id: &run_id,
                actor_id: "1",
                device_id: "device",
                client_conversation_id: Some(client_id),
            },
            1,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frozen.object_attachments, [selected]);
    events
        .validate_object_read(
            InputSubject {
                run_id: &run_id,
                actor_id: "1",
                device_id: "device",
                client_conversation_id: Some(client_id),
            },
            "device",
            1,
            &frozen,
            &frozen.object_attachments[0].envelope.allowed_destinations[0],
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
    let original_events = events.user_followups_after(&run_id, 0, 10).await.unwrap();
    let saved = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    for mutation in 0..3 {
        let mut retry = ask.clone();
        match mutation {
            0 => {} // Exact retry returns the original settled answer.
            1 => retry.question = "changed requirement".into(),
            _ => retry.selected_attachment_ids.clear(),
        }
        tokio::time::timeout(
            SCENARIO_TIMEOUT,
            run_turn_inner(
                connections.clone(),
                db.clone(),
                format!("retry-{mutation}"),
                "controller".into(),
                "offline-host".into(),
                crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                "device".into(),
                retry,
                None,
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            events.user_followups_after(&run_id, 0, 10).await.unwrap(),
            original_events
        );
        assert_eq!(
            crate::entity::agent_session::Entity::find()
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            saved
        );
    }
    let receipts = crate::entity::model_egress_receipt::Entity::find()
        .all(&db)
        .await
        .unwrap();
    // The closed synthetic gateway also records one naming attempt. Exact
    // transport replay above must not create another main or title call.
    assert_eq!(receipts.len(), 2);
    db.close().await.unwrap();
}

mod activation_failure;
mod attachment_baseline;
mod background_service;
mod command_exemption;
mod legacy_file_calls;
mod retention;

mod question_schedule;
mod schedule_input;

#[actix_web::test]
async fn selectable_browser_opens_and_observes_the_same_signal_device() {
    selected_browser_on_signal(false, false, false).await;
}

#[actix_web::test]
async fn selectable_browser_uses_ai_review_on_the_original_signal_device() {
    selected_browser_on_signal(true, false, false).await;
}

#[actix_web::test]
async fn selectable_artifact_is_created_with_ai_review_on_the_original_signal_device() {
    selected_browser_on_signal(true, true, false).await;
}

#[actix_web::test]
async fn fixed_browser_uses_the_same_signal_device_action_route() {
    selected_browser_on_signal(false, false, true).await;
}

async fn selected_browser_on_signal(automatic: bool, artifact: bool, fixed: bool) {
    desk_diagnose_core::future::boxed(|| selected_native_flow(automatic, artifact, fixed, false))
        .await;
}

#[actix_web::test]
async fn approved_restore_roundtrip_on_the_original_device() {
    desk_diagnose_core::future::boxed(|| selected_native_flow(false, true, false, true)).await;
}

#[test]
fn approved_restore_roundtrip_fits_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        std::thread::Builder::new()
            .name("signal-restore".into())
            .stack_size(bytes)
            .spawn(|| {
                actix_web::rt::System::new().block_on(desk_diagnose_core::future::boxed(|| {
                    selected_native_flow(false, true, false, true)
                }));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

async fn confirm_file_recovery_registration(
    frame: &SignalingModel,
    source: &desk_signal_facade::model::connection::ConnectionState,
    run: &str,
) {
    use desk_agent_protocol::{authz::AuthorizedControlPayload, file_recovery::*};
    use desk_signal_facade::service::FileRecoveryObserver;
    assert_eq!(frame.signaling_type, SignalingType::ManageFileRecovery);
    let request: AuthorizedControlPayload<FileRecoveryRequest> = frame.get_data().unwrap();
    let FileRecoveryCommand::Query {
        conversation_id,
        after: None,
    } = request.inner.command
    else {
        panic!("expected backup registration query");
    };
    assert_eq!(conversation_id.as_deref(), Some(run));
    let reply = FileRecoveryReply {
        authority: "a".repeat(64),
        os_user: "501".into(),
        outcome: FileRecoveryOutcome::Page {
            page: FileRecoveryPageDto {
                execution_epoch: 7,
                policy: FileRecoveryPolicyDto {
                    retention_days: 7,
                    max_bytes: 104_857_600,
                },
                used_bytes: 0,
                reserved_bytes: 0,
                records: vec![],
                next_cursor: None,
                cleanup_warning: None,
                clock_confirmation_time_unix_ms: None,
                oldest_pending_at_unix_ms: None,
                oldest_pending_record: None,
            },
        },
    };
    let reply = SignalingModel::success_response(
        &frame.request_id,
        SignalingType::FileRecoveryManaged,
        None,
        None,
        Some(&reply),
    )
    .unwrap();
    desk_signal_facade::service::file_recovery::global_hub()
        .on_file_recovery_reply(source, &reply)
        .await;
}

async fn selected_native_flow(automatic: bool, artifact: bool, fixed: bool, restore: bool) {
    use super::permission_object::{tool_reply, tool_reply_with_id};
    use crate::controller::ai_agent_session::{PermissionDecisionBody, decide_permission_on};
    use desk_agent_protocol::{Capability, browser_control::*, computer_use::*};
    use desk_signal_facade::{model::os::OperationSystemEnum, service::ComputerActionObserver};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("selected-browser-model".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let target_id = format!("selected-browser-{}", uuid::Uuid::new_v4());
    let target = target_id.as_str();
    let connection_id = format!("live-{target}");
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    crate::device_code_store::get_or_create(&db, target)
        .await
        .unwrap();
    let mut edge = register_request_device(
        &connections,
        target,
        "Browser device",
        OperationSystemEnum::Mac,
    )
    .await
    .into_body();
    let now = desk_agent_data_store::datetime::utc_now();
    let expires_at = (now
        + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(3)))
    .to_rfc3339();
    let surface = ObjectRef {
        token: "paired-browser-surface".into(),
        snapshot_id: "paired-browser-snapshot".into(),
        object_kind: ObjectKind::BrowserSurface,
        expires_at: expires_at.clone(),
    };
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .update(
            &connection_id,
            ComputerUseReadiness {
                schema_version: COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at,
                server_api_version: 1,
                os: "macos".into(),
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "browser-worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                capabilities: [
                    Capability::BrowserPageObserve,
                    Capability::BrowserPageNavigateConfirmed,
                ]
                .into_iter()
                .chain(artifact.then_some(Capability::FileArtifactCreateConfirmed))
                .chain(restore.then_some(Capability::FilePatchConfirmed))
                .map(|capability| ComputerUseCapabilityReadiness {
                    capability,
                    adapter: ComputerUseAdapterRef {
                        kind: if matches!(
                            capability,
                            Capability::FileArtifactCreateConfirmed
                                | Capability::FilePatchConfirmed
                        ) {
                            ComputerUseAdapterKind::FileSystem
                        } else {
                            ComputerUseAdapterKind::BrowserExtension
                        },
                        version: if capability == Capability::FilePatchConfirmed {
                            desk_diagnose_core::ai_agent::TEXT_FILE_ADAPTER_VERSION
                        } else if capability == Capability::FileArtifactCreateConfirmed {
                            desk_diagnose_core::ai_agent::FILE_ARTIFACT_ADAPTER_VERSION
                        } else {
                            "1.7.0"
                        }
                        .into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                })
                .collect(),
                context_references: vec![ComputerUseContextReference {
                    capability: Capability::BrowserPageObserve,
                    object_ref: surface.clone(),
                }],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();

    let mut targets = vec![target.to_owned()];
    let mut other_edge = None;
    if restore {
        let peer = format!("{target}-peer");
        crate::device_code_store::get_or_create(&db, &peer)
            .await
            .unwrap();
        other_edge = Some(
            register_request_device(
                &connections,
                &peer,
                "Second device",
                OperationSystemEnum::Mac,
            )
            .await
            .into_body(),
        );
        let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
        let readiness = cache
            .get_fresh(&connection_id, jiff::Timestamp::now())
            .unwrap()
            .readiness;
        cache
            .update(&format!("live-{peer}"), readiness, jiff::Timestamp::now())
            .unwrap();
        targets.push(peer);
    }
    let owner = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let actor = owner.to_string();
    // Parallel fixtures use separate databases but share the process-wide
    // pending-action registry. Keep their derived dispatch IDs distinct.
    let client_id = uuid::Uuid::new_v4().to_string();
    let client = client_id.as_str();
    let storage = if fixed { target } else { "" };
    let run = if fixed {
        derive_conversation_key(&actor, target, Some(client), "selected-browser-input")
    } else {
        derive_agent_conversation_key(&actor, AgentConversationScope::Personal, client)
    };
    if artifact {
        use desk_agent_data_store::device_roster::{personal_selection_key, replace};
        use desk_diagnose_core::file_scope::{transaction::*, *};
        replace(
            &db,
            &actor,
            &personal_selection_key(&run),
            0,
            targets.clone(),
        )
        .await
        .unwrap();
        crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
            .with_client_metadata(
                Some(client.into()),
                desk_diagnose_core::session::AgentSessionSurface::AiAgent,
            )
            .update_file_scope(
                &FileScopeUpdate {
                    subject: FileScopeSubject {
                        actor_id: actor.clone(),
                        device_id: target.into(),
                        conversation_id: run.clone(),
                    },
                    client_conversation_id: client.into(),
                    client_request_id: "selected-output".into(),
                    expected_revision: 0,
                    mutation: FileScopeMutation::Select {
                        proposal: DirectoryProposal {
                            source_directory_handle: None,
                            request_id: "selected-output".into(),
                            requested_path: "/output".into(),
                            canonical_path: "/output".into(),
                            purpose: "Save the owner result".into(),
                            source: DirectoryConsentSource::OwnerSelection,
                            directory: ObjectRef {
                                token: "selected-output".into(),
                                snapshot_id: "output-snapshot".into(),
                                object_kind: ObjectKind::Directory,
                                expires_at: desk_utils::datetime::rfc3339(
                                    jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
                                ),
                            },
                        },
                    },
                },
                desk_agent_data_store::datetime::utc_now(),
            )
            .await
            .unwrap();
    }
    let name = if artifact {
        "create_text_file"
    } else {
        "browser_open_page"
    };
    let mut exact = if artifact {
        json!({"file_name":"selected.txt","content_utf8":"owner content"})
    } else {
        json!({"target":{"url":"https://example.com/"}})
    };
    if restore {
        exact["target_ref"] = json!(target);
    }
    let gateway = actix_web::rt::spawn(async move {
        // The model loads/calls the tool directly; the missing grant becomes the proposal.
        capture_request_with_tool_or_describe(&listener, name, |_| {
            tool_reply_with_id("call-proposal", name, exact.clone())
        })
        .await;
        // Once approved, the server runs the paused call; the model sees its
        // result next without calling it again.
        if !artifact {
            capture_request_with_tool_or_describe(&listener, "browser_take_snapshot", |request| {
                let result = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|message| {
                        message["role"] == "tool" && message["tool_call_id"] == "call-proposal"
                    })
                    .expect("the model received the selected device's browser receipt");
                let text = result["content"].as_str().unwrap();
                let result: Value =
                    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"));
                let page_id = result
                    .pointer("/page/page_id")
                    .or_else(|| result.pointer("/output/value/page/page_id"))
                    .expect("the opened browser page has a model-visible reference");
                tool_reply(
                    "browser_take_snapshot",
                    json!({"page_id":page_id,"max_elements":8}),
                )
            })
            .await;
        }
        if restore {
            capture_request_with_tool_or_describe(&listener, "restore_changes", |request| {
                let created = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call-proposal")
                    .unwrap();
                let result: Value =
                    serde_json::from_str(created["content"].as_str().unwrap()).unwrap();
                assert_eq!(result["change"], "c1", "{result}");
                tool_reply_with_id(
                    "call-undo",
                    "restore_changes",
                    json!({"change":result["change"]}),
                )
            })
            .await;
        }
        let reply = memory_sse(json!({"content":"Selected device action finished"}), "stop");
        capture_openai_answer_with_title(&listener, &reply).await
    });
    run_turn(
        connections.clone(),
        db.clone(),
        "selected-browser-input".into(),
        "owner-browser".into(),
        if fixed {
            connection_id.clone()
        } else {
            String::new()
        },
        owner,
        storage.into(),
        AiAgentAsk {
            question: if restore {
                "Create selected.txt, then undo its creation"
            } else if artifact {
                "Create selected.txt with owner content in the approved directory"
            } else {
                "Open example.com and inspect the page"
            }
            .into(),
            client_message_id: "browser-input".into(),
            conversation_id: Some(client.into()),
            client_timezone: "UTC".into(),
            target_refs: if fixed { vec![] } else { targets },
            ..Default::default()
        },
    )
    .await;
    let store = crate::agent_session_store::SignalAgentSessionStore::new(db.clone());
    let approve = async |expected_tool: &str| {
        let session = tokio::time::timeout(MODEL_IO_TIMEOUT, async {
            loop {
                let session = store
                    .read_snapshot_for_subject(&run, &actor, storage)
                    .await
                    .unwrap()
                    .unwrap();
                if session
                    .permission_requests
                    .last()
                    .is_some_and(|r| r.items[0].tool_name == expected_tool)
                {
                    break session;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("approval persisted");
        let request = session
            .permission_requests
            .last()
            .expect("selected browser permission was saved");
        assert_eq!(request.selected_device_id(), Some(target));
        let item = &request.items[0];
        let decision: PermissionDecisionBody = serde_json::from_value(json!({
        "conversation":client, "connection":if fixed { Some(&connection_id) } else { None }, "requestId":request.request_id, "items":[{
            "itemId":item.item_id, "decision":"approve","resource_scope":item.resource_scope,
            "operation_scope":item.operation_scope,"ttl_seconds":60,"max_uses":1
        }]
    }))
    .unwrap();
        if automatic {
            use crate::config::ConfigConnection;
            let reviewer = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = reviewer.local_addr().unwrap();
            let mut config = crate::approval_model_provider::ApprovalModelConfig {
                enabled: true,
                ..Default::default()
            };
            config.gateway.wire_protocol =
                Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
            config.gateway.model = Some("browser-reviewer".into());
            config.gateway.base_url = Some(format!("http://{address}"));
            config.gateway.api_key = Some("test-only-key".into());
            db.config_context()
                .update::<_, sea_orm::DbErr, _>(|file| {
                    file.approval_gateway = config;
                    Ok(Some(()))
                })
                .await
                .unwrap();
            let now = jiff::Timestamp::now().as_millisecond() as u64;
            crate::agent_approval_store::discover_default_review_roots(&db, 0, 64, now)
                .await
                .unwrap();
            let (pending, _) =
                crate::agent_approval_store::pending_permission_reviews(&db, 0, 64, now)
                    .await
                    .unwrap();
            let review = pending
                .into_iter()
                .find(|review| review.request_id == request.request_id)
                .expect("the original device browser permission is eligible for AI review");
            assert_eq!(review.target_device_id, target);
            let (_, applied) = tokio::time::timeout(MODEL_IO_TIMEOUT, async {
                tokio::join!(
                    capture_one_openai_request_with_reply(&reviewer, |body| {
                        super::desktop_permission::concrete_review_reply(body, true)
                    }),
                    crate::approval_dispatch::process_pending_permission_review(
                        db.clone(),
                        connections.clone(),
                        review
                    ),
                )
            })
            .await
            .unwrap();
            assert!(applied);
        } else {
            let response = decide_permission_on(&db, connections.clone(), web::Json(decision))
                .await
                .unwrap();
            let payload: Value = serde_json::from_slice(
                &actix_web::body::to_bytes(response.into_body())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(payload["data"]["state"], "approved", "{payload}");
        }
    };
    approve(name).await;
    let source = connections
        .read()
        .await
        .get(&connection_id)
        .unwrap()
        .clone();
    let observer = crate::remote_tool_edge::SignalComputerActionObserver::new(
        crate::remote_tool_edge::global_computer_action_pending(),
        db.clone(),
    );

    let mut opened = None;
    for step in 0..if artifact && !restore { 1 } else { 2 } {
        let restoring = restore && step == 1;
        if restoring {
            approve("restore_changes").await;
        }

        macro_rules! receive {
            () => {
                match tokio::time::timeout(MODEL_IO_TIMEOUT, receive_device_frame_from(&mut edge))
                    .await
                {
                    Ok(frame) => frame,
                    Err(error) => {
                        let state = store
                            .read_snapshot_for_subject(&run, &actor, storage)
                            .await
                            .unwrap()
                            .unwrap();
                        panic!(
                            "selected native dispatch: {error}; terminal={:?}; messages={:?}",
                            state.terminal_error,
                            state
                                .messages
                                .iter()
                                .rev()
                                .take(5)
                                .map(|message| (&message.role, &message.text))
                                .collect::<Vec<_>>()
                        );
                    }
                }
            };
        }
        let frame = receive!();
        let frame = if artifact {
            if restore {
                let row = crate::entity::agent_session::Entity::find()
                    .filter(crate::entity::agent_session::Column::ConversationId.eq(&run))
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap();
                let live = desk_diagnose_core::session::PersistedAgentSession::decode_boxed_json(
                    &row.state_json,
                )
                .unwrap();
                let interval = desk_agent_data_store::snapshot_input::latest(&db, &run)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (
                        interval.state.as_str(),
                        interval.lease_token,
                        interval.input_revision
                    ),
                    ("open", live.lease_token as i64, live.input_revision as i64),
                    "snapshot for {:?} via {}",
                    live.trigger_origin,
                    interval.trigger_kind
                );
            }
            confirm_file_recovery_registration(&frame, &source, &run).await;
            receive!()
        } else {
            frame
        };
        assert_eq!(frame.signaling_type, SignalingType::DispatchComputerAction);
        let wrapper: desk_agent_protocol::authz::AuthorizedControlPayload<serde_json::Value> =
            frame.get_data().unwrap();
        if artifact {
            let registration = wrapper.authz.file_recovery_registration.as_ref().unwrap();
            assert_eq!(registration.execution_epoch, 7);
            assert_eq!(registration.authority, "a".repeat(64));
            assert_eq!(registration.os_user, "501");
        }
        let plan: SealedComputerActionPlan = serde_json::from_value(wrapper.inner).unwrap();
        assert_eq!(plan.device_id, target);
        if artifact {
            assert_eq!(plan.actions[0].target.token, "selected-output");
        } else {
            assert_eq!(plan.actions[0].target, surface);
        }
        let output = if restoring {
            desk_diagnose_core::provider_preflight::text_file::restore_fixture::restored(&plan)
        } else if artifact {
            let ComputerActionKind::File(FilePatchAction::CreateTextArtifact {
                file_name,
                content_utf8,
            }) = &plan.actions[0].action
            else {
                panic!("expected create-new file")
            };
            assert_eq!(file_name, "selected.txt");
            assert_eq!(content_utf8, "owner content");
            let digest = format!("{:x}", Sha256::digest(content_utf8.as_bytes()));
            desk_diagnose_core::provider_preflight::text_file::restore_fixture::created(
                CreatedFileArtifactOutput {
                    file: ObjectRef {
                        token: "created-on-selected-device".into(),
                        snapshot_id: "created-snapshot".into(),
                        object_kind: ObjectKind::File,
                        expires_at: desk_utils::datetime::rfc3339(
                            jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
                        ),
                    },
                    file_name: file_name.clone(),
                    media_type: "text/plain;charset=utf-8".into(),
                    size_bytes: content_utf8.len() as u64,
                    digest_sha256: digest.clone(),
                    content: desk_agent_protocol::data_lineage::ContentRef::Artifact {
                        artifact_id: "created-on-selected-device".into(),
                        sha256: digest,
                        size_bytes: content_utf8.len() as u64,
                        media_type: "text/plain;charset=utf-8".into(),
                    },
                },
            )
        } else {
            let ComputerActionKind::Browser(action) = &plan.actions[0].action else {
                panic!("expected browser action")
            };
            let now = jiff::Timestamp::now().as_millisecond() as u64;
            let (outcome, page, snapshot) = match (&action.action, step) {
                (BrowserAction::OpenPage { target: navigation }, 0) => {
                    assert_eq!(navigation.url, "https://example.com/");
                    let page: BrowserPageRef = serde_json::from_value(json!({
                    "schema_version":BROWSER_CONTROL_SCHEMA_VERSION,
                    "adapter":{"engine":"chrome_extension","device_id":target,
                        "os_session_id":"session","browser_major_version":144,"browser_version":"144.0.0.0",
                        "adapter_id":"fixture","adapter_version":"1.7.0","profile_incarnation":"profile","connection_revision":1},
                    "page_id":"fixture-tab","page_incarnation":"fixture-page",
                    "origin":navigation.origin,"document_revision":1,
                    "url_sha256":format!("{:x}", Sha256::digest(navigation.url.as_bytes())),
                    "observed_at_unix_ms":now
                })).unwrap();
                    opened = Some(page.clone());
                    (BrowserActionOutcome::PageOpened, page, None)
                }
                (
                    BrowserAction::TakeSnapshot {
                        page,
                        max_elements: 8,
                    },
                    1,
                ) => {
                    assert_eq!(Some(page), opened.as_ref());
                    let snapshot: BrowserSemanticSnapshot = serde_json::from_value(json!({
                        "schema_version": BROWSER_CONTROL_SCHEMA_VERSION,
                        "page":page,"elements":[],"truncated":false,"captured_at_unix_ms":now
                    }))
                    .unwrap();
                    (
                        BrowserActionOutcome::SnapshotCaptured,
                        page.clone(),
                        Some(snapshot),
                    )
                }
                _ => panic!("wrong browser step: {:?}", action.action),
            };
            ComputerActionOutput::Browser(BrowserActionResult {
                schema_version: BROWSER_CONTROL_SCHEMA_VERSION,
                call_id: action.call_id.clone(),
                outcome,
                page,
                snapshot,
                form_readback: vec![],
                completed_at_unix_ms: now,
            })
        };
        let completed = ComputerActionCompleted {
            work_id: plan.work_id,
            action_request_id: plan.action_request_id,
            execution_generation: plan.execution_generation.clone(),
            result: ComputerActionResultClass::Verified,
            facts: vec![ComputerActionStepFact {
                index: 0,
                changed: step == 0 || restoring,
                verified: true,
                summary: "Browser fixture".into(),
            }],
            message: None,
            output: Some(output),
        };
        let response = SignalingModel::new(
            &plan.execution_generation,
            SignalingType::ComputerActionCompleted,
            None,
            None,
            Some(serde_json::to_value(completed).unwrap()),
            None,
        );
        observer
            .on_computer_action_lifecycle(&source, &response)
            .await;
    }
    let (last, _) = tokio::time::timeout(MODEL_IO_TIMEOUT, gateway)
        .await
        .unwrap()
        .unwrap();
    if let Some(peer) = &mut other_edge {
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                receive_device_frame_from(peer)
            )
            .await
            .is_err(),
            "the peer received an action for the original device"
        );
    }
    if restore {
        let row = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(&run))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let session =
            desk_diagnose_core::session::PersistedAgentSession::decode_boxed_json(&row.state_json)
                .unwrap();
        desk_diagnose_core::provider_preflight::text_file::restore_fixture::assert_reversible(
            &session,
            target,
            jiff::Timestamp::now().as_millisecond() as u64,
        );
    }
    assert!(String::from_utf8_lossy(&last).contains(if artifact {
        "selected.txt"
    } else {
        "snapshot_captured"
    }));
}

#[actix_web::test]
async fn selectable_goal_retains_its_device_across_signal_segments() {
    use desk_diagnose_core::goal::GoalState;
    use desk_signal_facade::model::os::OperationSystemEnum;
    use serde_json::json;
    let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("goal-fixture".into()),
            reasoning_contract: desk_diagnose_core::model_profile::ReasoningContract::DeepseekChat,
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_bytes: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let _peer = register_request_device(
        &connections,
        "goal-mac",
        "Original Mac",
        OperationSystemEnum::Mac,
    )
    .await;
    crate::device_code_store::get_or_create(&db, "goal-mac")
        .await
        .unwrap();
    let actor = crate::control_authorizer::SINGLE_ACCOUNT_USER_ID;
    let ask = AiAgentAsk {
        intent: desk_agent_protocol::ai_agent::AgentInputIntent::StartGoal {
            previous_completed_goal_id: None,
        },
        target_refs: vec!["goal-mac".into()],
        question: "Investigate the selected Mac".into(),
        client_message_id: "goal-input".into(),
        conversation_id: Some("goal-conversation".into()),
        client_timezone: "UTC".into(),
        ..Default::default()
    };
    let first = memory_sse(
        json!({"reasoning_content":"fixture replay","tool_calls":[report_test_call("continue-goal", "control_goal",
        json!({"decision":"continue","message":"Continue on the original device"}))]}),
        "tool_calls",
    );
    let gateway_listener = listener.clone();
    let gateway = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_sse(gateway_listener.as_ref(), &first).await
    });
    tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        run_turn(
            connections.clone(),
            db.clone(),
            "goal-frame".into(),
            "goal-browser".into(),
            String::new(),
            actor,
            String::new(),
            ask,
        ),
    )
    .await
    .expect("the native goal entry must settle its first segment");
    let rows = crate::entity::agent_session::Entity::find()
        .all(&db)
        .await
        .unwrap();
    let states = rows.iter().map(|row| {
        let value: serde_json::Value=serde_json::from_str(&row.state_json).unwrap();
        json!({"input_revision":value["input_revision"],"turn_state":value["turn_state"],"terminal_error":value["terminal_error"]})
    }).collect::<Vec<_>>();
    let owner = actor.to_string();
    let run = derive_agent_conversation_key(
        &owner,
        AgentConversationScope::Personal,
        "goal-conversation",
    );
    let original = crate::agent_goal_store::load_latest_for_subject(&db, &run, &owner, "")
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("goal admission missing; states={states:?}"));
    assert_eq!(original.execution_target.device_id, "goal-mac");
    assert!(original.device_id.is_empty());
    assert_eq!(original.state, GoalState::Queued, "states={states:?}");
    assert_eq!(original.slice_seq, 1, "states={states:?}");
    tokio::time::timeout(MODEL_IO_TIMEOUT, gateway)
        .await
        .unwrap()
        .unwrap();
    let gate =
        crate::ai_agent_gate::AiAgentGate::new(desk_agent_protocol::ai_agent::AiAgentSettings {
            revision: 1,
            enabled: true,
        });
    let gateway_listener = listener.clone();
    let response = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_reply(gateway_listener.as_ref(), |body| {
            let text = String::from_utf8_lossy(body);
            let request: serde_json::Value = serde_json::from_slice(body).unwrap();
            let messages = request["messages"].as_array().unwrap();
            let catalogue = messages
                .iter()
                .filter_map(|m| m["content"].as_str())
                .find(|content| content.contains("\"request_devices\""))
                .expect("goal request_devices catalogue");
            assert!(catalogue.contains("\"target_ref\":\"dev1\""), "{catalogue}");
            assert!(!text.contains("goal-mac"), "{text}");
            let original = messages.iter().find(|m| m["tool_calls"][0]["id"] == "continue-goal").unwrap();
            assert_eq!(original["reasoning_content"], "fixture replay");
            assert!(messages.iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == "continue-goal"));
            assert!(!messages.iter().any(|m| m["role"] == "assistant" && m["content"] == "Continue on the original device"));
            memory_sse(json!({"tool_calls":[report_test_call("finish-goal","control_goal",
                json!({"decision":"blocked","message":"Waiting for the owner after checking the original target"}))]}),"tool_calls")
        }).await
    });
    let outcome = tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        resume_queued_goal(connections, db.clone(), &gate, original.clone()),
    )
    .await
    .unwrap();
    assert!(outcome.is_ok(), "{outcome:?}");
    let resumed = crate::agent_goal_store::load_latest_for_subject(&db, &run, &owner, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.execution_target, original.execution_target);
    assert_eq!(resumed.slice_seq, 2);
    assert_eq!(resumed.state, GoalState::Blocked);
    tokio::time::timeout(MODEL_IO_TIMEOUT, response)
        .await
        .unwrap()
        .unwrap();
}

#[actix_web::test]
async fn scheduler_scans_a_stale_policy_goal_only_once() {
    use desk_diagnose_core::{
        goal::{GOAL_POLICY_CHANGED, GoalModelBinding},
        session::PersistedAgentSession,
    };
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
        Set,
    };

    use crate::{
        agent_goal_store as goals,
        agent_run_event_store::{self as events, StartUserGoal},
        entity::{agent_run_event, agent_session},
    };
    use desk_signal_facade::model::os::OperationSystemEnum;
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    let mut input =
        events::tests::goal_input("legacy-event", "legacy-goal", "Work on the original device");
    input.device_id = "stale-policy-fixture".into();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let _peer = register_request_device(
        &connections,
        &input.device_id,
        "Fixture device",
        OperationSystemEnum::Mac,
    )
    .await;
    let now = desk_agent_data_store::datetime::utc_now();
    let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
    let connection = format!("live-{}", input.device_id);
    cache
        .update(
            &connection,
            desk_agent_protocol::computer_use::ComputerUseReadiness {
                schema_version: desk_agent_protocol::computer_use::COMPUTER_USE_SCHEMA_VERSION,
                revision: 1,
                observed_at: now.to_rfc3339(),
                expires_at: (now
                    + desk_agent_data_store::datetime::database_interval(
                        jiff::SignedDuration::from_secs(45),
                    ))
                .to_rfc3339(),
                os: "macos".into(),
                server_api_version: desk_server_version::SERVER_API_VERSION,
                interactive_session_incarnation: "fixture-worker".into(),
                interactive_user_home: None,
                local_ceiling_revision: 1,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                unattended_command_execution: false,
                capabilities: vec![],
                context_references: vec![],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    let executor = crate::schedule_executor::SignalScheduleExecutor::new(
        db.clone(),
        connections,
        crate::ai_agent_gate::global_ai_agent_gate(),
    );

    input.created_at = desk_utils::datetime::rfc3339(jiff::Timestamp::now());
    let start = StartUserGoal {
        goal_id: "legacy-policy-goal".into(),
        previous_completed_goal_id: None,
        model_binding: GoalModelBinding::from_destination(
            &input
                .message
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations[0],
        )
        .unwrap(),
    };
    SignalAgentRunEventStore::new(db.clone())
        .append_user_goal(&input, start)
        .await
        .unwrap();
    let row = agent_session::Entity::find()
        .filter(agent_session::Column::ConversationId.eq(&input.run_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut legacy = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    legacy.policy_revision = 0;
    let mut row = row.into_active_model();
    row.state_json = Set(legacy.encode_json_for_storage().unwrap());
    row.update(&db).await.unwrap();
    let events = || {
        agent_run_event::Entity::find()
            .filter(agent_run_event::Column::RunId.eq(&input.run_id))
            .count(&db)
    };
    let load = || goals::load_for_subject(&db, &input.run_id, &input.actor_id, &input.device_id);
    let queued = load().await.unwrap().unwrap();
    let before = events().await.unwrap();
    assert_eq!(executor.scan_once(0).await.unwrap().goal_scanned, 1);
    let paused = load().await.unwrap().unwrap();
    assert_eq!(paused.status_reason.as_deref(), Some(GOAL_POLICY_CHANGED));
    assert_eq!(
        paused.state,
        desk_diagnose_core::goal::GoalState::Paused(
            desk_diagnose_core::goal::GoalPauseReason::Recovery
        )
    );
    assert_eq!(paused.state_version, queued.state_version + 1);
    assert_eq!(paused.slice_seq, 0);
    assert_eq!(events().await.unwrap(), before + 1);
    assert_eq!(executor.scan_once(0).await.unwrap().goal_scanned, 0);
    assert_eq!(load().await.unwrap().unwrap(), paused);
    assert_eq!(events().await.unwrap(), before + 1);
    cache.remove_connection(&connection);
}
