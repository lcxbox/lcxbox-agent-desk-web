//! A real ready worker must not prevent visible answers from being searchable.
use super::*;
use actix_web::FromRequest;
use desk_agent_protocol::{
    ai_agent::{
        owner_history::AgentHistorySearchRequest, user_instructions::AgentDataSettingsUpdate,
    },
    computer_use::*,
};
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
use desk_signal_facade::model::{
    auth_context::AuthContext, connection::ConnectionModel, signal::RemoteDeskTypeEnum,
    version::VersionInfo,
};
use sea_orm::{ColumnTrait, QueryFilter};
use std::sync::Arc;

mod provider {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/agent_reply_gateway.rs"
    ));
}

#[actix_web::test]
async fn worker_home_answer_is_indexed_and_found_by_owner_and_other_conversation_tools() {
    scenario(None).await;
}

#[actix_web::test]
async fn worker_home_reply_and_history_tools_fit_small_stacks() {
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        scenario(Some(bytes)).await;
    }
}

async fn scenario(stack_bytes: Option<usize>) {
    // File backing preserves state when a small-stack runtime retires a pool connection.
    let directory = tempfile::tempdir().unwrap();
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("reply.db").display()
    );
    let db = crate::config::test_support::Database::connect(database_url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    let gateway = provider::start().await;
    crate::model_provider::save(
        &db,
        crate::model_provider::ModelProviderConfig {
            wire_protocol: Some(
                desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions,
            ),
            model: Some("reply-model".into()),
            base_url: Some(gateway.url.clone()),
            api_key: Some("test-only".into()),
            max_context_tokens: Some(131_072),
            runtime_max_output_tokens: 4096,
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
            automatic_memory_enabled: false,
            model_history_search_enabled: true,
            explanation_version: settings.explanation_version,
        },
    )
    .await
    .unwrap();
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
    let host = format!("reply-host-{}", uuid::Uuid::new_v4());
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
                interactive_session_incarnation: "reply-worker".into(),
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
    for (conversation, input, question) in [
        ("answer-source", "first", "Explain the result"),
        (
            "answer-search",
            "search",
            "Find the answer from my previous conversation",
        ),
        ("answer-source", "followup", "Explain the next step"),
    ] {
        let (run_connections, run_db, run_host) = (connections.clone(), db.clone(), host.clone());
        provider::run_on_stack(stack_bytes, move || async move {
            tokio::time::timeout(
                SCENARIO_TIMEOUT,
                run_turn_inner(
                    run_connections,
                    run_db,
                    format!("transport-{input}"),
                    "controller".into(),
                    run_host,
                    crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                    "device".into(),
                    AiAgentAsk {
                        client_timezone: "UTC".into(),
                        question: question.into(),
                        client_message_id: format!("input-{input}"),
                        conversation_id: Some(conversation.into()),
                        ..Default::default()
                    },
                    None,
                ),
            )
            .await
            .unwrap();
        })
        .await;
        if input == "first" {
            let query: AgentHistorySearchRequest =
                serde_json::from_value(serde_json::json!({"queries":["Cobaltarchive"]})).unwrap();
            let found = crate::agent_data_store::owner_history_search(
                &db,
                &query,
                jiff::Timestamp::now().as_millisecond() as u64,
            )
            .await
            .unwrap();
            let archives = crate::entity::agent_model_output::Entity::find()
                .all(&db)
                .await
                .unwrap();
            let mut metadata = Vec::with_capacity(archives.len());
            for row in archives {
                let proof = crate::agent_data_store::output_archive::decode_row_on(&db, row)
                    .await
                    .unwrap()
                    .proof;
                let inputs = proof
                    .sources
                    .input_snapshot
                    .policy_sources()
                    .into_iter()
                    .zip(&proof.input_policies.leaves)
                    .map(|(source, leaf)| {
                        (
                            source.source_provider_id().to_owned(),
                            source.source_tool_name().to_owned(),
                            leaf.as_ref().map(|value| value.contract),
                        )
                    })
                    .collect::<Vec<_>>();
                metadata.push((proof.retained_policy.is_some(), inputs));
            }
            assert_eq!(
                found.fragments.len(),
                1,
                "the actual answer must enter the owner search index: {metadata:?}"
            );
            assert_eq!(
                found.fragments[0].source.content.as_deref(),
                Some(provider::ANSWER)
            );
            *gateway.source_id.lock().unwrap() = found.fragments[0].source.source_id.clone();
        }
    }
    let rows = crate::entity::agent_history::Entity::find()
        .filter(crate::entity::agent_history::Column::Kind.eq("agent_message"))
        .all(&db)
        .await
        .unwrap();
    assert!(rows.iter().any(|row| row.content == provider::ANSWER));
    let followup: AgentHistorySearchRequest =
        serde_json::from_value(serde_json::json!({"queries":["Jadefollowup"]})).unwrap();
    let found = crate::agent_data_store::owner_history_search(
        &db,
        &followup,
        jiff::Timestamp::now().as_millisecond() as u64,
    )
    .await
    .unwrap();
    assert_eq!(found.fragments.len(), 1);
    assert_eq!(
        found.fragments[0].source.content.as_deref(),
        Some(provider::FOLLOWUP)
    );
    let policy = crate::config::ConfigConnection::config_read(&db)
        .await
        .agent_data_policy
        .clone();
    assert!(rows.iter().all(|row| row.expires_at_ms - row.recorded_at_ms
        == i64::from(policy.history_retention_days) * 86_400_000));
    let calls = gateway.requests.lock().unwrap().len();
    assert_eq!(
        calls, 8,
        "three answers, two title calls, history load and the search/read tool roundtrips"
    );
    let session =
        crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(
                derive_conversation_key("1", "device", Some("answer-search"), "unused"),
            ))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
    let saved =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&session.state_json)
            .unwrap();
    assert!(
        saved
            .conversation
            .iter()
            .any(|message| message.text == "Found the previous reply.")
    );
    gateway.stop().await;
}

mod cross_protocol_mock {
    use desk_diagnose_core::model_profile::WireProtocol;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(super) struct CapturedRequest {
        pub(super) path: String,
        pub(super) body: Value,
    }

    pub(super) struct MockGateway {
        pub(super) url: String,
        pub(super) protocol: Arc<Mutex<WireProtocol>>,
        pub(super) requests: Arc<Mutex<Vec<CapturedRequest>>>,
        shutdown: tokio::sync::watch::Sender<bool>,
    }

    impl MockGateway {
        pub(super) async fn start(initial: WireProtocol) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let protocol = Arc::new(Mutex::new(initial));
            let requests = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
            let (shutdown, mut rx) = tokio::sync::watch::channel(false);

            let proto_ref = protocol.clone();
            let req_ref = requests.clone();
            actix_web::rt::spawn(async move {
                loop {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        accepted = listener.accept() => {
                            let Ok((mut socket, _)) = accepted else { break };
                            let proto = *proto_ref.lock().unwrap();
                            let req_ref = req_ref.clone();
                            actix_web::rt::spawn(async move {
                                let mut buf = Vec::new();
                                loop {
                                    let mut chunk = [0_u8; 8192];
                                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                                    if n == 0 {
                                        break;
                                    }
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(head) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                        let headers = String::from_utf8_lossy(&buf[..head]);
                                        let len = headers.lines().find_map(|line| {
                                            let (k, v) = line.split_once(':')?;
                                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                                        }).unwrap_or(0);
                                        if buf.len() >= head + 4 + len {
                                            let req_line = headers.lines().next().unwrap_or("");
                                            let path = req_line.split_whitespace().nth(1).unwrap_or("").to_string();
                                            let body: Value = serde_json::from_slice(&buf[head + 4..head + 4 + len]).unwrap_or(Value::Null);
                                            let body_text = serde_json::to_string(&body).unwrap_or_default();
                                            let is_title = body_text.contains("conversation title");
                                            let has_tool_result = match proto {
                                                WireProtocol::OpenAiChatCompletions => body["messages"].as_array().is_some_and(|m| m.iter().any(|item| item["role"] == "tool")),
                                                WireProtocol::OpenAiResponses => body["input"].as_array().is_some_and(|m| m.iter().any(|item| item["type"] == "function_call_output")),
                                                WireProtocol::AnthropicMessages => body["messages"].as_array().is_some_and(|m| m.iter().any(|item| item["content"].as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result")))),
                                            };
                                            let has_non_title_before = req_ref.lock().unwrap().iter().any(|r| {
                                                !serde_json::to_string(&r.body).unwrap_or_default().contains("conversation title")
                                            });
                                            req_ref.lock().unwrap().push(CapturedRequest { path, body });
                                            let sse = if is_title {
                                                render_text_sse(proto, "{\"title\":\"Cross Protocol\"}")
                                            } else if !has_non_title_before && !has_tool_result {
                                                render_tool_call_sse(proto)
                                            } else {
                                                render_text_sse(proto, "cross-protocol-reply")
                                            };
                                            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                                            let _ = socket.write_all(resp.as_bytes()).await;
                                            break;
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
            });
            Self {
                url,
                protocol,
                requests,
                shutdown,
            }
        }

        pub(super) fn stop(&self) {
            let _ = self.shutdown.send(true);
        }
    }

    fn render_tool_call_sse(proto: WireProtocol) -> String {
        match proto {
            WireProtocol::OpenAiChatCompletions => {
                let d1 = serde_json::json!({
                    "choices": [{
                        "delta": {
                            "reasoning_content": "opaque chat reasoning",
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_cross_1",
                                "type": "function",
                                "function": {"name": "agent_history_search", "arguments": "{\"queries\":[\"CrossToken\"]}"}
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 8}
                });
                format!("data: {d1}\n\ndata: [DONE]\n\n")
            }
            WireProtocol::OpenAiResponses => {
                let item = serde_json::json!({
                    "type": "function_call",
                    "id": "fc_cross_1",
                    "call_id": "call_cross_1",
                    "name": "agent_history_search",
                    "arguments": "{\"queries\":[\"CrossToken\"]}"
                });
                let ev_done = serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": item});
                let ev_comp = serde_json::json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "output": [item], "usage": {"input_tokens": 12, "output_tokens": 8}}
                });
                format!("data: {ev_done}\n\ndata: {ev_comp}\n\n")
            }
            WireProtocol::AnthropicMessages => {
                let s0 = serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 12}}});
                let t0 = serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": "sig-secret-1"}});
                let t1 = serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "anthropic private thoughts"}});
                let t2 = serde_json::json!({"type": "content_block_stop", "index": 0});
                let c0 = serde_json::json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "call_cross_1", "name": "agent_history_search", "input": {}}});
                let c1 = serde_json::json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"queries\":[\"CrossToken\"]}"}});
                let c2 = serde_json::json!({"type": "content_block_stop", "index": 1});
                let m1 = serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 8}});
                let m2 = serde_json::json!({"type": "message_stop"});
                format!(
                    "data: {s0}\n\ndata: {t0}\n\ndata: {t1}\n\ndata: {t2}\n\ndata: {c0}\n\ndata: {c1}\n\ndata: {c2}\n\ndata: {m1}\n\ndata: {m2}\n\n"
                )
            }
        }
    }

    fn render_text_sse(proto: WireProtocol, text: &str) -> String {
        match proto {
            WireProtocol::OpenAiChatCompletions => {
                let d1 = serde_json::json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}});
                format!("data: {d1}\n\ndata: [DONE]\n\n")
            }
            WireProtocol::OpenAiResponses => {
                let item = serde_json::json!({
                    "type": "message",
                    "id": "msg_cross_1",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]
                });
                let ev_done = serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": item});
                let ev_comp = serde_json::json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "output": [item], "usage": {"input_tokens": 10, "output_tokens": 5}}
                });
                format!("data: {ev_done}\n\ndata: {ev_comp}\n\n")
            }
            WireProtocol::AnthropicMessages => {
                let s0 = serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}});
                let c0 = serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}});
                let c1 = serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}});
                let c2 = serde_json::json!({"type": "content_block_stop", "index": 0});
                let m1 = serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}});
                let m2 = serde_json::json!({"type": "message_stop"});
                format!(
                    "data: {s0}\n\ndata: {c0}\n\ndata: {c1}\n\ndata: {c2}\n\ndata: {m1}\n\ndata: {m2}\n\n"
                )
            }
        }
    }
}

#[actix_web::test]
async fn cross_protocol_continuation_covers_all_six_directions_stripping_foreign_signatures_and_isolating_gateways()
 {
    use crate::config::ConfigConnection;
    use desk_diagnose_core::model_profile::{OutputLimitField, WireProtocol};
    let protocols = [
        WireProtocol::OpenAiChatCompletions,
        WireProtocol::OpenAiResponses,
        WireProtocol::AnthropicMessages,
    ];
    let pairs: Vec<(WireProtocol, WireProtocol)> = protocols
        .iter()
        .flat_map(|a| {
            protocols
                .iter()
                .filter(move |b| *b != a)
                .map(move |b| (*a, *b))
        })
        .collect();
    assert_eq!(pairs.len(), 6);

    for (first_proto, second_proto) in pairs {
        let directory = tempfile::tempdir().unwrap();
        let database_url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("cross.db").display()
        );
        let db = crate::config::test_support::Database::connect(database_url)
            .await
            .unwrap();
        crate::db::initialize_schema(&db).await.unwrap();
        crate::ai_agent_gate::enable_test_host();

        let gateway = cross_protocol_mock::MockGateway::start(first_proto).await;
        let output_field = |proto| match proto {
            WireProtocol::OpenAiResponses => OutputLimitField::MaxOutputTokens,
            _ => OutputLimitField::MaxTokens,
        };
        crate::model_provider::save(
            &db,
            crate::model_provider::ModelProviderConfig {
                wire_protocol: Some(first_proto),
                model: Some("first-model".into()),
                supports_image_input: true,
                base_url: Some(gateway.url.clone()),
                api_key: Some("k-1".into()),
                max_context_tokens: Some(262_144),
                runtime_max_output_tokens: 4096,
                output_limit_field: output_field(first_proto),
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
                automatic_memory_enabled: false,
                model_history_search_enabled: true,
                explanation_version: settings.explanation_version,
            },
        )
        .await
        .unwrap();

        let connections = web::Data::new(SharedConnectionMap::new());
        let host = format!("cross-host-{}", uuid::Uuid::new_v4());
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
        connections.write().await.insert(host.clone(), {
            let (client_id, model) = (SignalingPeer {
                version_info: Some(VersionInfo {
                    api_version: 1,
                    build_number: 1,
                    commit_hash: "fixture".into(),
                    debug_build: true,
                }),
                peer: PeerInfo {
                    remote_desk_type: RemoteDeskTypeEnum::Server,
                    operation_system: Default::default(),
                    display_name: None,
                },
                server: Some(ServerRegistration {
                    client_id: "device".into(),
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
                model: ConnectionModel {
                    device_id: None,
                    owner_node_id: None,
                    requester_is_owner: false,
                    ..model
                }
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
                    interactive_session_incarnation: "cross-worker".into(),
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

        run_turn_inner(
            connections.clone(),
            db.clone(),
            "t1".into(),
            "controller".into(),
            host.clone(),
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            "device".into(),
            AiAgentAsk {
                client_timezone: "UTC".into(),
                question: "Search history token".into(),
                client_message_id: "m1".into(),
                conversation_id: Some("conv-cross".into()),
                ..Default::default()
            },
            None,
        )
        .await;

        let session_row = crate::entity::agent_session::Entity::find()
            .filter(crate::entity::agent_session::Column::ConversationId.eq(
                derive_conversation_key("1", "device", Some("conv-cross"), "unused"),
            ))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let before_state_json = session_row.state_json.clone();

        // Update independent approval gateway: must not mutate main ai_gateway.
        db.config_context()
            .update::<_, sea_orm::DbErr, _>(|cfg| {
                cfg.approval_gateway.enabled = false;
                Ok(Some(()))
            })
            .await
            .unwrap();
        assert_eq!(
            crate::model_provider::load(&db)
                .await
                .unwrap()
                .wire_protocol,
            Some(first_proto)
        );

        // Switch main gateway to second_proto with tighter context window and image input disabled.
        *gateway.protocol.lock().unwrap() = second_proto;
        let second_start_idx = gateway.requests.lock().unwrap().len();
        crate::model_provider::save(
            &db,
            crate::model_provider::ModelProviderConfig {
                wire_protocol: Some(second_proto),
                model: Some("second-model".into()),
                supports_image_input: false,
                base_url: Some(gateway.url.clone()),
                api_key: Some("k-2".into()),
                max_context_tokens: Some(65_536),
                runtime_max_output_tokens: 4096,
                output_limit_field: output_field(second_proto),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        run_turn_inner(
            connections,
            db.clone(),
            "t2".into(),
            "controller".into(),
            host,
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            "device".into(),
            AiAgentAsk {
                client_timezone: "UTC".into(),
                question: "Continue after protocol switch".into(),
                client_message_id: "m2".into(),
                conversation_id: Some("conv-cross".into()),
                ..Default::default()
            },
            None,
        )
        .await;

        let captured = gateway.requests.lock().unwrap();
        let follow = captured[second_start_idx..]
            .iter()
            .find(|r| {
                !serde_json::to_string(&r.body)
                    .unwrap_or_default()
                    .contains("conversation title")
            })
            .expect("second turn main model request");
        let expected_path = match second_proto {
            WireProtocol::OpenAiChatCompletions => "/chat/completions",
            WireProtocol::OpenAiResponses => "/responses",
            WireProtocol::AnthropicMessages => "/v1/messages",
        };
        assert_eq!(follow.path, expected_path);
        let serialized = follow.body.to_string();
        assert!(serialized.contains("Continue after protocol switch"));
        assert!(serialized.contains("cross-protocol-reply"));
        assert!(serialized.contains("call_cross_1"));
        assert!(
            !serialized.contains("sig-secret-1"),
            "foreign Anthropic signature leaked into {second_proto:?}"
        );
        assert!(!serialized.contains("anthropic private thoughts"));
        assert!(!serialized.contains("opaque chat reasoning"));
        assert_ne!(before_state_json, "");
        gateway.stop();
    }
}
