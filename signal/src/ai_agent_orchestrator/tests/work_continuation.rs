//! A finished command continues the owner's requirement through the ordinary turn.
use super::*;
use actix_web::FromRequest;
use desk_agent_protocol::computer_use::*;
use desk_diagnose_core::session::PersistedAgentSession;
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
use desk_signal_facade::model::{
    auth_context::AuthContext, connection::ConnectionModel, signal::RemoteDeskTypeEnum,
    version::VersionInfo,
};
use sea_orm::{ColumnTrait, QueryFilter};
use std::sync::Arc;

const CONVERSATION: &str = "work-continuation";

async fn stored(db: &DatabaseConnection, conversation_id: &str) -> PersistedAgentSession {
    let row = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(conversation_id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    PersistedAgentSession::decode_json(&row.state_json).unwrap()
}

/// A connected device host with current readiness, so turns advertise the
/// ordinary device tools.
async fn connected_host() -> (web::Data<SharedConnectionMap>, String) {
    let connections = web::Data::new(SharedConnectionMap::new());
    let (request, mut payload) = actix_web::test::TestRequest::get()
        .insert_header(("connection", "upgrade"))
        .insert_header(("upgrade", "websocket"))
        .insert_header(("sec-websocket-version", "13"))
        .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .to_http_parts();
    let (_response, socket, _stream) = actix_ws::handle(
        &request,
        web::Payload::from_request(&request, &mut payload)
            .await
            .unwrap(),
    )
    .unwrap();
    let host = format!("continuation-host-{}", uuid::Uuid::new_v4());
    connections.write().await.insert(host.clone(), {
        let (client_id, model) = (SignalingPeer {
            version_info: Some(VersionInfo {
                api_version: 1,
                build_number: 1,
                commit_hash: "fixture".into(),
                debug_build: cfg!(debug_assertions),
            }),
            peer: PeerInfo {
                remote_desk_type: RemoteDeskTypeEnum::Server,
                operation_system: Default::default(),
                display_name: None,
            },
            server: (Some("device".into())).map(|client_id| ServerRegistration {
                client_id,
                exec_capabilities: HostExecCapabilities {
                    available_exec_shells: Vec::new(),
                    exec_pty: false,
                    exec_pty_elevation: false,
                    max_ai_command_runtime_ms: None,
                    receives_secrets: false,
                },
                ai_agent_settings: desk_agent_protocol::ai_agent::AiAgentSettings {
                    revision: 0,
                    enabled: false,
                },
            }),
        })
        .into_connection_model(host.clone(), None);
        ConnectionState {
            lifecycle: Default::default(),
            client_id,
            model: (ConnectionModel {
                device_id: None,
                owner_node_id: None,
                requester_is_owner: false,
                ..model
            })
            .into(),
            session: Arc::new(tokio::sync::RwLock::new(socket)),
            terminal_connection_ids: Default::default(),
            request_callback_map: Default::default(),
            device_code: None,
            auth_context: AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
        }
    });
    let now = desk_agent_data_store::datetime::utc_now();
    crate::computer_use_readiness::global_computer_use_readiness_cache()
        .update(
            &host,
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
                interactive_user_home: Some("/Users/fixture".into()),
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "continuation-worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                unattended_desktop_actions: false,
                unattended_output_input: false,
                capabilities: vec![],
                context_references: vec![],
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    (connections, host)
}

#[actix_web::test]
async fn finished_command_continues_with_history_and_tools_then_drains_its_trigger() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("continuation.db").display()
    );
    let db = crate::config::test_support::Database::connect(database_url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("continuation-model".into()),
            base_url: Some(format!("http://{address}")),
            api_key: Some("test-only".into()),
            max_context_tokens: Some(131_072),
            runtime_max_output_tokens: 4096,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (connections, host) = connected_host().await;
    let sse = |text: &str| {
        format!(
            "data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices":[{"delta":{"content":text}}]})
        )
    };
    let (first_reply, second_reply) = (sse("The wait is running."), sse("All work is finished."));
    let capture = actix_web::rt::spawn(async move {
        let (first, _title) = capture_openai_answer_with_title(&listener, &first_reply).await;
        let second = capture_one_openai_request_with_sse(&listener, &second_reply).await;
        (first, second)
    });
    tokio::time::timeout(
        SCENARIO_TIMEOUT,
        run_turn_inner(
            connections.clone(),
            db.clone(),
            "transport-first".into(),
            "controller".into(),
            host.clone(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            "device".into(),
            AiAgentAsk {
                client_timezone: "UTC".into(),
                question: "Wait for the command, then report".into(),
                client_message_id: "input-first".into(),
                conversation_id: Some(CONVERSATION.into()),
                ..Default::default()
            },
            None,
        ),
    )
    .await
    .unwrap();
    let conversation_id = crate::entity::agent_session::Entity::find()
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .conversation_id;
    let session = stored(&db, &conversation_id).await;
    let user =
        desk_diagnose_core::permission_resume::latest_user_requirement(&session.conversation)
            .unwrap();
    let envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                "command-finished-marker",
            ))
            .build(),
        user.data_envelope.as_ref(),
        "signal-exec:task:done",
        "command_run",
        false,
    )
    .unwrap();
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(
            session.client_conversation_id.clone(),
            AgentSessionSurface::AiAgent,
        )
        .deliver_work_completion_with_envelope(
            &conversation_id,
            1,
            desk_diagnose_core::session::WorkKind::AgentExec,
            "signal-exec:task:done",
            "generation",
            "call-wait",
            "task",
            "command-finished-marker",
            envelope,
            desk_diagnose_core::seam::ToolOutputFormat::Text,
            Default::default(),
            None,
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap();
    let session = stored(&db, &conversation_id).await;
    assert_eq!(session.pending_auto_triggers.len(), 1);
    let chain = session.chain_id.clone();

    let outcome = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        resume_after_work_completion(connections.clone(), db.clone(), host, session, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::Answered("All work is finished.".into())
    );
    let (_first, second) = tokio::time::timeout(SCENARIO_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&second).unwrap();
    assert!(
        body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty()),
        "the continuation must advertise the ordinary tools"
    );
    let messages = body["messages"].to_string();
    assert!(messages.contains("The wait is running."), "{messages}");
    assert!(messages.contains("command-finished-marker"), "{messages}");
    assert!(messages.contains("grants no new permission"), "{messages}");
    assert!(!messages.contains("No tools are available"), "{messages}");

    let after = stored(&db, &conversation_id).await;
    assert_eq!(
        after.trigger_origin,
        desk_diagnose_core::session::TriggerOrigin::WorkContinuation
    );
    assert!(after.pending_auto_triggers.is_empty());
    assert_eq!(after.automation_turns_used, 1);
    assert_eq!(after.chain_id, chain);
    assert_eq!(
        desk_diagnose_core::permission_resume::latest_user_requirement(&after.conversation)
            .unwrap()
            .message_id,
        "input-first"
    );
}

/// A database with the provider pointing at `address`, whose personal
/// conversation ran owner turn A that left a command running and then the
/// owner's newer request B, answered by the fake gateway.
async fn seeded_conversation(
    path: &std::path::Path,
    listener: std::sync::Arc<tokio::net::TcpListener>,
    connections: &web::Data<SharedConnectionMap>,
) -> DatabaseConnection {
    let db = crate::config::test_support::Database::connect(format!(
        "sqlite://{}?mode=rwc",
        path.display()
    ))
    .await
    .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("continuation-model".into()),
            base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
            api_key: Some("test-only".into()),
            max_context_tokens: Some(131_072),
            runtime_max_output_tokens: 4096,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // The owner's personal conversation selects the connected device.
    crate::device_code_store::get_or_create(&db, "device")
        .await
        .unwrap();
    let reply = sse("The command is running.");
    let first_listener = listener.clone();
    let first = actix_web::rt::spawn(async move {
        capture_openai_answer_with_title(first_listener.as_ref(), &reply).await
    });
    owner_turn(
        &db,
        connections,
        "input-first",
        "Check the service, then report",
    )
    .await;
    tokio::time::timeout(MODEL_IO_TIMEOUT, first)
        .await
        .unwrap()
        .unwrap();
    // The owner's newer request B, with its own requirement.
    let reply = sse("Checking the logs.");
    let second = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_sse(listener.as_ref(), &reply).await
    });
    owner_turn(&db, connections, "input-second", SECOND_REQUEST).await;
    tokio::time::timeout(MODEL_IO_TIMEOUT, second)
        .await
        .unwrap()
        .unwrap();
    db
}

const SECOND_REQUEST: &str = "Now check the service logs instead";

fn sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices":[{"delta":{"content":text}}]})
    )
}

/// The owner's turn in their personal conversation on the connected device.
async fn owner_turn(
    db: &DatabaseConnection,
    connections: &web::Data<SharedConnectionMap>,
    id: &str,
    question: &str,
) {
    tokio::time::timeout(
        SCENARIO_TIMEOUT,
        run_turn_inner(
            connections.clone(),
            db.clone(),
            format!("transport-{id}"),
            "controller".into(),
            String::new(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            String::new(),
            AiAgentAsk {
                client_timezone: "UTC".into(),
                question: question.into(),
                client_message_id: id.into(),
                conversation_id: Some(CONVERSATION.into()),
                target_refs: vec!["device".into()],
                ..Default::default()
            },
            None,
        ),
    )
    .await
    .unwrap();
}

/// Write A's late command result into the conversation as the publisher does,
/// with the origin of A's dispatch: its input, control revision, device and
/// turn.
async fn deliver_late_result(db: &DatabaseConnection) -> PersistedAgentSession {
    let conversation_id = crate::entity::agent_session::Entity::find()
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .conversation_id;
    let session = stored(db, &conversation_id).await;
    let user =
        desk_diagnose_core::permission_resume::latest_user_requirement(&session.conversation)
            .unwrap();
    assert_eq!(user.message_id, "input-second");
    // A's command task on the device.
    crate::agent_exec_store::SignalAgentExecStore::new(db.clone())
        .create(
            "task",
            "generation",
            &conversation_id,
            "call-wait",
            "device-connection",
            "device",
            desk_agent_data_store::datetime::utc_now(),
        )
        .await
        .unwrap();
    let first = session
        .conversation
        .iter()
        .find(|message| message.message_id == "input-first")
        .unwrap();
    let envelope = desk_diagnose_core::model_message_labels::named_envelope(
        &desk_diagnose_core::model_content::ModelContent::builder()
            .unverified(&desk_diagnose_core::model_content::Unverified::new(
                "late-result-marker",
            ))
            .build(),
        user.data_envelope.as_ref(),
        "signal-exec:task:done",
        "command_run",
        false,
    )
    .unwrap();
    crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(
            session.client_conversation_id.clone(),
            AgentSessionSurface::AiAgent,
        )
        .deliver_work_completion_with_envelope(
            &conversation_id,
            1,
            desk_diagnose_core::session::WorkKind::AgentExec,
            "signal-exec:task:done",
            "generation",
            "call-wait",
            "task",
            "late-result-marker",
            envelope,
            desk_diagnose_core::seam::ToolOutputFormat::Text,
            Default::default(),
            Some(crate::agent_session_store::CompletionInput::Command {
                input_revision: 1,
                control_revision: session.control_revision,
                service: false,
                device_id: "device".into(),
                turn_id: first.turn_id.clone().unwrap(),
            }),
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap();
    stored(db, &conversation_id).await
}

/// What a continuation sends about a late command result is what the owner
/// would send on their own next turn: from the same conversation and
/// destination, the continuation's final request carries no message the
/// owner's next request lacks, and both carry the result unchanged. A's
/// result arrives after the owner's newer request B: the continuation runs
/// B's requirement from its own trigger.
#[actix_web::test]
async fn a_continuation_sends_nothing_beyond_the_owners_next_turn() {
    let directory = tempfile::tempdir().unwrap();
    crate::ai_agent_gate::enable_test_host();
    let listener = std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    let (connections, _host) = connected_host().await;
    let continued_db = seeded_conversation(
        &directory.path().join("continued.db"),
        listener.clone(),
        &connections,
    )
    .await;
    let owner_db = seeded_conversation(
        &directory.path().join("owner.db"),
        listener.clone(),
        &connections,
    )
    .await;
    // The owner's side writes the same result without a continuation.
    crate::automation_policy::set_auto_trigger_for_test(&owner_db, false).await;
    let continued = deliver_late_result(&continued_db).await;
    assert_eq!(continued.pending_auto_triggers.len(), 1);
    assert!(
        deliver_late_result(&owner_db)
            .await
            .pending_auto_triggers
            .is_empty()
    );

    let capture_listener = listener.clone();
    let capture = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_sse(capture_listener.as_ref(), &sse("Continued.")).await
    });
    let event = continued.pending_auto_triggers[0].event_id.clone();
    let outcome = tokio::time::timeout(
        SCENARIO_TIMEOUT,
        resume_after_work_completion(
            connections.clone(),
            continued_db.clone(),
            String::new(),
            continued,
            Some(event),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("Continued.".into()));
    let continuation: serde_json::Value = serde_json::from_slice(
        &tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();

    let capture_listener = listener.clone();
    let capture = actix_web::rt::spawn(async move {
        capture_one_openai_request_with_sse(capture_listener.as_ref(), &sse("Reported.")).await
    });
    owner_turn(&owner_db, &connections, "input-next", "What did it print?").await;
    let owner: serde_json::Value = serde_json::from_slice(
        &tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();

    let messages = |request: &serde_json::Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] != "system")
            .cloned()
            .collect::<Vec<_>>()
    };
    let continuation = messages(&continuation);
    let owner = messages(&owner);
    for request in [&continuation, &owner] {
        assert_eq!(
            request
                .iter()
                .filter(|message| message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("late-result-marker")))
                .count(),
            1,
            "{request:#?}"
        );
    }
    // Beyond the owner's request the continuation adds only the server's
    // control event, which replays an owner message the owner's request
    // carries itself.
    let extra = continuation
        .iter()
        .filter(|message| !owner.contains(message))
        .collect::<Vec<_>>();
    let [event] = extra.as_slice() else {
        panic!("{extra:#?}")
    };
    let event = event["content"].as_str().unwrap();
    assert!(
        event.starts_with("AUTOMATIC SERVER CONTROL EVENT"),
        "{event}"
    );
    let replayed = event
        .split_once("<original_user_requirement>\n")
        .and_then(|(_, rest)| rest.split_once("\n</original_user_requirement>"))
        .unwrap()
        .0;
    assert!(
        owner
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == replayed),
        "{replayed}"
    );
    assert!(replayed.contains(SECOND_REQUEST), "{replayed}");
}
