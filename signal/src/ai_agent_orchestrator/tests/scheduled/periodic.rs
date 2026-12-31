//! A periodic conversation continuation created through the real
//! `request_scheduled_task` tool while the owner's service runs: its scheduled
//! run's actual model request offers the service's task tools and its own
//! task's management without the owner's planning and question tools, and
//! carries the run context, in a fixed-device conversation and in a personal
//! conversation without a fixed device. A settled last run completes the task.
use super::super::original_input::{memory_sse, register_request_device, tool_names};
use super::*;
use desk_diagnose_core::conversation_key::{AgentConversationScope, derive_agent_conversation_key};
use desk_signal_facade::model::os::OperationSystemEnum;
use serde_json::json;

const DEVICE: &str = "periodic-a";

pub(super) fn ready(connection: &str) {
    use desk_agent_protocol::computer_use::*;
    let now = desk_agent_data_store::datetime::utc_now();
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .update(
            connection,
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
                interactive_session_incarnation: "periodic-worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                unattended_desktop_actions: false,
                unattended_output_input: false,
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: desk_agent_protocol::Capability::SystemReadInfo,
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
}

/// A background service of the owner's turn, still running on the device.
async fn owner_service(db: &sea_orm::DatabaseConnection, conversation: &str) {
    use desk_diagnose_core::session::{ActionIdentity, ExecutionState};
    let now = desk_agent_data_store::datetime::utc_now();
    let service = crate::entity::agent_exec_task::ActiveModel {
        exec_request_id: Set("owner-service".into()),
        execution_generation: Set("service-generation".into()),
        conversation_id: Set(conversation.into()),
        tool_call_id: Set("service-call".into()),
        target_connection_id: Set(format!("live-{DEVICE}")),
        target_device_id: Set(DEVICE.into()),
        status: Set(crate::agent_exec_store::STATUS_RUNNING.into()),
        event_id: Set("service-completion".into()),
        delivery_state: Set("pending".into()),
        run_mode: Set(crate::agent_exec_store::RUN_MODE_BACKGROUND.into()),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(conversation))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    session.execution_state = ExecutionState::Executing {
        action: ActionIdentity::agent_exec(service.id, "owner-service", "service-generation"),
        run_mode: desk_agent_protocol::exec::ExecRunMode::Background,
    };
    let mut row: crate::entity::agent_session::ActiveModel = row.into();
    row.state_json = Set(session.encode_json_for_storage().unwrap());
    row.update(db).await.unwrap();
}

/// The request-only run context the request carries, decoded.
fn run_context(request: &serde_json::Value) -> Option<serde_json::Value> {
    request["messages"].as_array()?.iter().find_map(|message| {
        let text = message["content"].as_str()?;
        let start = text.find("{\"authority\":\"server_scheduled_run\"")?;
        let end = start + text[start..].find('}')? + 1;
        serde_json::from_str(&text[start..end]).ok()
    })
}

async fn periodic_run_offers_its_task_tools(fixed: bool, max_runs: u32) {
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
            model: Some("periodic-fixture".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only-key".into()),
            max_context_tokens: Some(131_072),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let connections = web::Data::new(SharedConnectionMap::new_oss());
    let _peer = register_request_device(
        &connections,
        DEVICE,
        "Periodic Mac",
        OperationSystemEnum::Mac,
    )
    .await;
    crate::device_code_store::get_or_create(&db, DEVICE)
        .await
        .unwrap();
    let connection = format!("live-{DEVICE}");
    ready(&connection);
    let gate =
        crate::ai_agent_gate::AiAgentGate::new(desk_agent_protocol::ai_agent::AiAgentSettings {
            revision: 1,
            enabled: true,
        });
    let client = if fixed {
        "periodic-fixed"
    } else {
        "periodic-personal"
    };
    let arguments = json!({
        "kind": "conversation_resume",
        "title": "Sample the service",
        "prompt": "Sample the service output",
        "rule": {"kind": "after_confirmation", "delay_seconds": 2, "every_seconds": 60},
        "until": {"max_runs": max_runs},
    })
    .to_string();
    let captured = listener.clone();
    let owner_gateway = actix_web::rt::spawn(async move {
        let propose = memory_sse(
            json!({"tool_calls":[{
                "index":0,"id":"periodic-propose","type":"function",
                "function":{"name":"schedule_request","arguments":arguments}
            }]}),
            "tool_calls",
        );
        let first = super::super::original_input::capture_request_with_tool_or_describe(
            captured.as_ref(),
            "schedule_request",
            |_| propose.clone(),
        )
        .await;
        let (receipt, _) = capture_openai_answer_with_title(captured.as_ref(), ANSWER).await;
        (first, receipt)
    });
    tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        run_turn_inner(
            connections.clone(),
            db.clone(),
            "periodic-input".into(),
            "browser".into(),
            if fixed {
                connection.clone()
            } else {
                String::new()
            },
            1,
            if fixed { DEVICE.into() } else { String::new() },
            AiAgentAsk {
                question: "Sample the service every minute".into(),
                client_message_id: "periodic-message".into(),
                conversation_id: Some(client.into()),
                client_timezone: "UTC".into(),
                target_refs: if fixed { vec![] } else { vec![DEVICE.into()] },
                ..Default::default()
            },
            None,
        ),
    )
    .await
    .unwrap();
    let (owner_request, receipt_request) = tokio::time::timeout(MODEL_IO_TIMEOUT, owner_gateway)
        .await
        .unwrap()
        .unwrap();
    let owner_request: serde_json::Value = serde_json::from_slice(&owner_request).unwrap();
    let owner_tools = tool_names(&owner_request);
    for tool in [
        "schedule_request",
        desk_agent_protocol::tool_names::ASK_USER,
    ] {
        assert!(
            owner_tools.iter().any(|name| name == tool),
            "{tool}: {owner_tools:?}"
        );
    }
    // The tool result is the receipt of the enabled periodic timer.
    let receipt_request: serde_json::Value = serde_json::from_slice(&receipt_request).unwrap();
    let receipt = receipt_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == "periodic-propose")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    for field in [
        r#""state":"active""#,
        r#""until""#,
        r#""max_runs""#,
        r#""every_seconds":60"#,
    ] {
        assert!(receipt.contains(field), "{field}: {receipt}");
    }
    let store = ScheduleStore::new(db.clone());
    let task = crate::entity::agent_schedule::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.status, "active");
    assert_eq!(task.target_device_id, DEVICE);
    let spec: ScheduleSpec = serde_json::from_str(&task.spec_json).unwrap();
    assert!(
        matches!(
            spec.rule,
            ScheduleRule::Interval {
                every_seconds: 60,
                ..
            }
        ),
        "{spec:?}"
    );
    let until = spec.until.clone().unwrap();
    assert_eq!(until.max_runs, Some(max_runs));
    assert!(until.end_at.is_some(), "the retention window fixes the end");

    let wait = task.next_run_at.unwrap() - store.database_time().await.unwrap() + 20;
    tokio::time::sleep(std::time::Duration::from_millis(wait.max(0) as u64)).await;
    let run = store
        .materialize_due(&task.schedule_id, task.revision)
        .await
        .unwrap()
        .unwrap();
    let conversation = if fixed {
        crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .conversation_id
    } else {
        derive_agent_conversation_key("1", AgentConversationScope::Personal, client)
    };
    // The owner's turn left a service running on the device.
    owner_service(&db, &conversation).await;
    let original = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .read_snapshot_for_subject(&conversation, "1", if fixed { DEVICE } else { "" })
        .await
        .unwrap()
        .unwrap();
    let claimed = store
        .claim_conversation_resume(ContinuationClaim {
            owner: 1,
            run_id: &run.run_id,
            node_id: "periodic-test",
            lease_seconds: 90,
            policy_revision: desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
            scope: original.scope_snapshot,
        })
        .await
        .unwrap();
    let (token, epoch) = (claimed.session.lease_token, claimed.run.lease_epoch);
    let capture = listener.clone();
    let gateway = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_sse(capture.as_ref(), ANSWER).await
    });
    let outcome = tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        resume_scheduled_turn(
            connections.clone(),
            db.clone(),
            &gate,
            connection.clone(),
            claimed,
            90,
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, Ok(LoopOutcome::Answered(_))),
        "{outcome:?}"
    );
    let request: serde_json::Value = serde_json::from_slice(
        &tokio::time::timeout(MODEL_IO_TIMEOUT, gateway)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let tools = tool_names(&request);
    for tool in [
        "command_read_output",
        "command_stop",
        "schedule_list",
        "schedule_cancel",
    ] {
        assert!(tools.iter().any(|name| name == tool), "{tool}: {tools:?}");
    }
    for tool in [
        "schedule_request",
        desk_agent_protocol::tool_names::ASK_USER,
    ] {
        assert!(!tools.iter().any(|name| name == tool), "{tool}: {tools:?}");
    }
    let context = run_context(&request).expect("the run context ends the request");
    assert_eq!(context["schedule_id"], task.schedule_id.as_str());
    assert_eq!(context["run_number"], 1);
    assert_eq!(context["max_runs"], max_runs);
    assert_eq!(context["last_run"], max_runs == 1);

    let settled = store
        .finish_answered_continuation(
            crate::schedule_store::ContinuationLease {
                owner: 1,
                run_id: &run.run_id,
                node_id: "periodic-test",
                run_epoch: epoch,
                session_token: token,
            },
            "captured-ok",
        )
        .await
        .unwrap();
    assert_eq!(settled.status, "succeeded");
    let task = store.read(1, &task.schedule_id).await.unwrap();
    if max_runs == 1 {
        assert_eq!(task.status, "completed");
        assert!(task.next_run_at.is_none());
    } else {
        assert_eq!(task.status, "active");
        assert!(task.next_run_at.is_some());
    }
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .remove_connection(&connection);
}

#[actix_web::test]
async fn a_fixed_device_periodic_run_offers_its_task_tools_and_run_context() {
    Box::pin(periodic_run_offers_its_task_tools(true, 2)).await;
}

#[actix_web::test]
async fn a_personal_periodic_last_run_offers_its_task_tools_and_run_context() {
    Box::pin(periodic_run_offers_its_task_tools(false, 1)).await;
}
