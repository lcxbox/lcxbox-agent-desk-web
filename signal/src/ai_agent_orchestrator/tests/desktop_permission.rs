//! Empty-context desktop permission decisions over the real model/edge transports.
use super::permission_object::{tool_reply, tool_reply_with_id};
use super::*;
use crate::remote_tool_edge::SignalRemoteToolObserver;
use desk_agent_protocol::computer_use::*;
use desk_agent_protocol::remote_tool::{RemoteToolOutput, RemoteToolRequest, RemoteToolResponse};
use desk_agent_protocol::{AgentOutcome, ContextKind, ReadContextInput};
use desk_diagnose_core::{
    chunk::chunk_bytes,
    dynamic_run::{PermissionDecisionItem, PermissionItemDecision},
    session::PersistedAgentSession,
};
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
use desk_signal_facade::{
    model::{
        auth_context::AuthContext, connection::ConnectionModel, signal::RemoteDeskTypeEnum,
        version::VersionInfo,
    },
    service::{ComputerActionObserver, RemoteToolObserver},
};
use futures_util::{SinkExt, StreamExt};
use std::{sync::Arc, time::Duration};

#[actix_web::test]
async fn unselected_desktop_read_requires_owner_approval_and_resumes_over_transport() {
    run_desktop_case(true, "inspect_desktop_session").await;
}

#[actix_web::test]
async fn rejected_desktop_permission_resumes_without_reading() {
    run_desktop_case(false, "inspect_desktop_session").await;
}

#[actix_web::test]
async fn unselected_semantic_ui_read_resumes_after_owner_approval() {
    run_desktop_case(true, "inspect_desktop_ui").await;
}

#[actix_web::test]
async fn ordinary_followup_reuses_approved_desktop_reads_over_transport() {
    run_desktop_case_kind(true, "inspect_desktop_ui", true).await;
}

#[actix_web::test]
async fn automatic_desktop_approval_corrects_extra_field_and_resumes_over_transport() {
    Box::pin(run_desktop_case_with_automatic(
        true,
        "inspect_desktop_session",
        false,
        true,
        false,
        false,
        false,
    ))
    .await;
}

#[actix_web::test]
async fn selectable_ui_scope_is_reviewed_and_dispatched_on_the_original_signal_device() {
    Box::pin(run_desktop_history_case(
        true,
        "inspect_desktop_ui",
        false,
        true,
        true,
        true,
        true,
        None,
        true,
        false,
    ))
    .await;
}

async fn run_desktop_case(approve: bool, read_name: &str) {
    run_desktop_case_kind(approve, read_name, false).await;
}

async fn run_desktop_case_kind(approve: bool, read_name: &str, ordinary_followup: bool) {
    Box::pin(run_desktop_case_with_automatic(
        approve,
        read_name,
        ordinary_followup,
        false,
        false,
        false,
        false,
    ))
    .await;
}

async fn run_desktop_case_with_automatic(
    approve: bool,
    read_name: &str,
    ordinary_followup: bool,
    automatic: bool,
    concrete: bool,
    approve_concrete: bool,
    verified_native: bool,
) {
    Box::pin(run_desktop_history_case(
        approve,
        read_name,
        ordinary_followup,
        automatic,
        concrete,
        approve_concrete,
        verified_native,
        None,
        false,
        false,
    ))
    .await;
}

#[derive(Clone, Copy)]
enum HistoryRoute {
    Permission,
    Goal,
}

#[allow(clippy::too_many_arguments)]
async fn run_desktop_history_case(
    approve: bool,
    read_name: &str,
    ordinary_followup: bool,
    automatic: bool,
    concrete: bool,
    approve_concrete: bool,
    verified_native: bool,
    retained_history: Option<HistoryRoute>,
    selectable: bool,
    same_turn_wait: bool,
) {
    let scenario_timeout = if selectable {
        Duration::from_secs(15)
    } else {
        SCENARIO_TIMEOUT
    };
    let storage_device = if selectable { "" } else { "device" };
    let selected_targets = if selectable {
        vec!["device".into()]
    } else {
        vec![]
    };
    let goal_route = matches!(retained_history, Some(HistoryRoute::Goal));
    let db = crate::config::test_support::Database::connect("sqlite::memory:")
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::ai_agent_gate::enable_test_host();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = crate::model_provider::ModelProviderConfig {
        wire_protocol: Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions),
        model: Some("fake-model".into()),
        base_url: Some(format!("http://{address}")),
        api_key: Some("test-only-key".into()),
        max_context_bytes: Some(131_072),
        runtime_max_output_tokens: 128_000,
        ..Default::default()
    };
    crate::model_provider::save(&db, config).await.unwrap();
    let registry = ai_agent_provider_registry();
    let capability = registry.capability_for_tool(read_name).unwrap();
    let mut replies = vec![
        tool_reply("describe_tools", serde_json::json!({"tool_names":[read_name]})),
        // The direct read pauses as its own approval request.
        tool_reply_with_id(
            "call-proposal",
            read_name,
            if read_name == "inspect_desktop_ui" { serde_json::json!({"query":"Calendar"}) } else { serde_json::json!({}) },
        ),
        "data: {\"choices\":[{\"delta\":{\"content\":\"object-read-complete\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into(),
    ];
    // An approval resume, including a goal continuation, runs the paused call
    // itself. A new owner message closes the wait instead, so the model calls
    // the read again there.
    let repeats = ordinary_followup;
    if repeats && approve {
        replies.insert(
            2,
            tool_reply(
                read_name,
                if read_name == "inspect_desktop_ui" {
                    serde_json::json!({"query":"Calendar"})
                } else {
                    serde_json::json!({})
                },
            ),
        );
    }
    if concrete {
        replies[0] = tool_reply(
            "describe_tools",
            serde_json::json!({"tool_names":[read_name,"execute_ui_actions"]}),
        );
        let ui_input = {
            let mut input = serde_json::json!({
                "application_id":"a1", "steps":[{"element_id":"e1", "action":{"kind":"select"}}]
            });
            // A model in a multi-device conversation copies the device
            // selector from the device tools; it must name the same device.
            if selectable {
                input["target_ref"] = serde_json::json!("device");
            }
            input
        };
        // The first UI call pauses for its application approval; the same
        // call runs after approval.
        let at = replies.len() - 1;
        let write_reply = if same_turn_wait {
            let wait_input = serde_json::json!({
                "element_id": "e1",
                "element_only": true,
                "wait": {"condition": "enabled", "timeout_ms": 500}
            });
            let delta = serde_json::json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call-ui-permission",
                                "type": "function",
                                "function": {"name": "execute_ui_actions", "arguments": ui_input.to_string()}
                            },
                            {
                                "index": 1,
                                "id": "call-ui-wait",
                                "type": "function",
                                "function": {"name": "inspect_desktop_ui", "arguments": wait_input.to_string()}
                            }
                        ]
                    }
                }]
            });
            format!(
                "data: {delta}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":5,\"completion_tokens\":2}}}}\n\ndata: [DONE]\n\n"
            )
        } else {
            tool_reply_with_id("call-ui-permission", "execute_ui_actions", ui_input.clone())
        };
        replies.insert(at, write_reply);
        if repeats {
            replies.insert(at + 1, tool_reply("execute_ui_actions", ui_input));
        }
    }
    if goal_route {
        *replies.last_mut().unwrap() = tool_reply(
            "control_goal",
            serde_json::json!({"decision":"complete", "message":"object-read-complete"}),
        );
    }
    let capture = actix_web::rt::spawn(async move {
        let mut bodies = Vec::new();
        for reply in replies {
            bodies.push(capture_one_openai_request_with_sse(&listener, &reply).await);
        }
        bodies
    });
    let map = Arc::new(SharedConnectionMap::new_oss());
    let pending = crate::remote_tool_edge::global_remote_tool_pending();
    let observer = Arc::new(SignalRemoteToolObserver::new(pending.clone()));
    let computer_observer = Arc::new(crate::remote_tool_edge::SignalComputerActionObserver::new(
        crate::remote_tool_edge::global_computer_action_pending(),
        db.clone(),
    ));
    let host = format!("host-{}", uuid::Uuid::new_v4());
    let notified = Arc::new(tokio::sync::Notify::new());
    let server_map = map.clone();
    let server_host = host.clone();
    let server_notify = notified.clone();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = actix_web::HttpServer::new(move || {
        let map = server_map.clone();
        let host = server_host.clone();
        let observer = observer.clone();
        let computer_observer = computer_observer.clone();
        let notify = server_notify.clone();
        actix_web::App::new().route(
            "/edge",
            actix_web::web::get().to(
                move |request: actix_web::HttpRequest, payload: actix_web::web::Payload| {
                    let map = map.clone();
                    let host = host.clone();
                    let observer = observer.clone();
                    let computer_observer = computer_observer.clone();
                    let notify = notify.clone();
                    async move {
                        let (response, socket, mut stream) = actix_ws::handle(&request, payload)?;
                        let peer = {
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
                                server: (Some("device".into())).map(|client_id| {
                                    ServerRegistration {
                                        client_id,
                                        exec_capabilities: HostExecCapabilities {
                                            available_exec_shells: Vec::new(),
                                            exec_pty: false,
                                            exec_pty_elevation: false,
                                            max_ai_command_runtime_ms: None,
                                            receives_secrets: false,
                                        },
                                        ai_agent_settings:
                                            desk_agent_protocol::ai_agent::AiAgentSettings {
                                                revision: 0,
                                                enabled: true,
                                            },
                                    }
                                }),
                            })
                            .into_connection_model(host.clone(), None);
                            ConnectionState {
                                lifecycle: Default::default(),
                                client_id,
                                model: (ConnectionModel {
                                    device_id: Some("device".into()),
                                    owner_node_id: None,
                                    requester_is_owner: false,
                                    ..model
                                })
                                .into(),
                                session: Arc::new(tokio::sync::RwLock::new(socket)),
                                terminal_connection_ids: Default::default(),
                                request_callback_map: Default::default(),
                                device_code: None,
                                auth_context: AuthContext::token_auth(
                                    1,
                                    1,
                                    RemoteDeskTypeEnum::Server,
                                ),
                            }
                        };
                        map.write().await.insert(host, peer.clone());
                        notify.notify_one();
                        actix_web::rt::spawn(async move {
                            while let Some(Ok(message)) = stream.next().await {
                                match message {
                                    actix_ws::Message::Text(text) => {
                                        let frame: SignalingModel =
                                            serde_json::from_str(&text).unwrap();
                                        observer.on_remote_tool_response(&peer, &frame).await;
                                        computer_observer
                                            .on_computer_action_lifecycle(&peer, &frame)
                                            .await;
                                    }
                                    actix_ws::Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        });
                        Ok::<_, actix_web::Error>(response)
                    }
                },
            ),
        )
    })
    .workers(1)
    .disable_signals()
    .shutdown_timeout(1)
    .listen(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    let task = actix_web::rt::spawn(server);
    let (_, mut socket) = awc::Client::default()
        .ws(format!("http://{address}/edge"))
        .connect()
        .await
        .unwrap();
    tokio::time::timeout(MODEL_IO_TIMEOUT, notified.notified())
        .await
        .unwrap();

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
                interactive_user_home: None,
                exec_sandbox: desk_agent_protocol::exec::ExecSandboxSupport::Supported,
                exec_identity: desk_agent_protocol::exec::ExecIdentity {
                    elevated: false,
                    system: false,
                    root: false,
                },
                interactive_session_incarnation: "worker".into(),
                local_ceiling_revision: 1,
                unattended_command_execution: false,
                capabilities: if concrete {
                    vec![
                        capability.required_capability,
                        desk_agent_protocol::Capability::DesktopUiActionConfirmed,
                        desk_agent_protocol::Capability::DesktopSessionInspect,
                    ]
                } else {
                    vec![capability.required_capability]
                }
                .into_iter()
                .map(|capability| ComputerUseCapabilityReadiness {
                    capability,
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: if concrete {
                            desk_diagnose_core::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION
                        } else {
                            "1"
                        }
                        .into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                })
                .collect(),
                context_references: if same_turn_wait {
                    vec![ComputerUseContextReference {
                        capability: desk_agent_protocol::Capability::DesktopUiInspect,
                        object_ref: ObjectRef {
                            object_kind: ObjectKind::DesktopSession,
                            token: "desktop".into(),
                            snapshot_id: "ui-snapshot".into(),
                            expires_at: String::new(),
                        },
                    }]
                } else {
                    vec![]
                },
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    let connections = web::Data::from(map.clone());
    let client_id = "desktop-permission";
    crate::device_code_store::get_or_create(&db, "device")
        .await
        .unwrap();
    let run_id = if selectable {
        derive_agent_conversation_key("1", AgentConversationScope::Personal, client_id)
    } else {
        derive_conversation_key("1", storage_device, Some(client_id), "unused")
    };
    let stack_probe = retained_history.map(|_| crate::stack_probe::start(&run_id));
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some(client_id.into()), AgentSessionSurface::AiAgent);
    actix_web::rt::spawn(run_turn_inner(
        connections.clone(),
        db.clone(),
        "first".into(),
        "controller".into(),
        if selectable {
            String::new()
        } else {
            host.clone()
        },
        1,
        storage_device.into(),
        AiAgentAsk {
            client_timezone: "UTC".into(),
            temporary_conversation: None,
            question: "Inspect the desktop session".into(),
            intent: if goal_route {
                desk_agent_protocol::ai_agent::AgentInputIntent::StartGoal {
                    previous_completed_goal_id: None,
                }
            } else {
                Default::default()
            },
            target_refs: selected_targets.clone(),
            client_message_id: "input".into(),
            conversation_id: Some(client_id.into()),
            ..Default::default()
        },
        None,
    ))
    .await
    .unwrap();
    let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    assert!(
        !snapshot
            .scope_snapshot
            .granted
            .contains(&capability.required_capability)
    );
    assert_eq!(
        snapshot.permission_requests.len(),
        1,
        "{:?}",
        (
            snapshot.terminal_error.as_ref(),
            snapshot
                .messages
                .iter()
                .map(|m| (&m.role, &m.text))
                .collect::<Vec<_>>()
        )
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(25), socket.next())
            .await
            .is_err(),
        "no desktop read before approval"
    );
    let request = &snapshot.permission_requests[0];
    let (registry, inventory, _, _) = current_capability_projection(
        &db,
        connections.as_ref(),
        Some(&host),
        ModelCapabilities { image_input: false },
    )
    .await;
    if automatic {
        approve_in_dispatcher_task(
            &db,
            &sessions,
            &run_id,
            &request.request_id,
            &registry,
            &inventory,
        )
        .await;
    } else {
        sessions
            .decide_permission_request(
                &run_id,
                "1",
                storage_device,
                &request.request_id,
                vec![PermissionDecisionItem {
                    item_id: request.items[0].item_id.clone(),
                    decision: if approve {
                        PermissionItemDecision::Approve {
                            resource_scope: request.items[0].resource_scope.clone(),
                            operation_scope: request.items[0].operation_scope.clone(),
                            export_destinations: vec![],
                            max_uses: 1,
                        }
                    } else {
                        PermissionItemDecision::Deny
                    },
                }],
                crate::agent_session_store::PermissionGrantIssuanceContext {
                    surface:
                        desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                    registry: &registry,
                    inventory: &inventory,
                    readiness_revision: 1,
                    now_unix_ms: jiff::Timestamp::now().as_millisecond() as u64,
                    implicit_fresh_object_refs: &[],
                },
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            )
            .await
            .unwrap();
    }
    // Match the controller's existing resume task boundary; the large synthetic
    // peer fixture must not remain on the product poll stack.
    let resume = {
        let connections = connections.clone();
        let db = db.clone();
        let host = host.clone();
        let run_id = run_id.clone();
        let permission_id = request.request_id.clone();
        actix_web::rt::spawn(async move {
            if ordinary_followup {
                run_turn_inner(
                    connections.clone(),
                    db.clone(),
                    "followup".into(),
                    "controller".into(),
                    if selectable {
                        String::new()
                    } else {
                        host.clone()
                    },
                    1,
                    storage_device.into(),
                    AiAgentAsk {
                        client_timezone: "UTC".into(),
                        temporary_conversation: None,
                        question: "Continue inspecting".into(),
                        target_refs: selected_targets.clone(),
                        client_message_id: "followup".into(),
                        conversation_id: Some(client_id.into()),
                        ..Default::default()
                    },
                    None,
                )
                .await;
            } else {
                resume_after_permission_decision(
                    connections.clone(),
                    db.clone(),
                    "resume".into(),
                    if selectable {
                        String::new()
                    } else {
                        host.clone()
                    },
                    1,
                    storage_device.into(),
                    run_id.clone(),
                    permission_id,
                    AiAgentAsk {
                        client_timezone: "UTC".into(),
                        temporary_conversation: None,
                        question: "Inspect the desktop session".into(),
                        client_message_id: "resume".into(),
                        conversation_id: Some(client_id.into()),
                        ..Default::default()
                    },
                )
                .await;
                if goal_route {
                    resume_latest_goal(&connections, &db, &run_id).await;
                }
            }
        })
    };
    if !approve {
        tokio::time::timeout(MODEL_IO_TIMEOUT, resume)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), socket.next())
                .await
                .is_err()
        );
        let bodies = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bodies.len(), 3);
        let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .list_for_subject(&run_id, "1", "device")
            .await
            .unwrap();
        assert!(grants.is_empty());
        socket.send(awc::ws::Message::Close(None)).await.unwrap();
        drop(socket);
        map.write().await.clear();
        crate::test_server::stop_and_join(&handle, task).await;
        db.close().await.unwrap();
        return;
    }
    let peer = async {
        let Some(Ok(awc::ws::Frame::Text(text))) = socket.next().await else {
            panic!("missing desktop read")
        };
        let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
        let request: RemoteToolRequest = frame.get_data().unwrap();
        assert!(matches!(
            request.envelope.operation.input,
            ReadContextInput {
                kind: ContextKind::DesktopSessionInspect(_) | ContextKind::DesktopUiInspect(_)
            }
        ));
        let mut output = RemoteToolOutput {
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::DesktopSessionInspect(
                    DesktopSessionInspectOutput {
                        session: ObjectRef {
                            token: "session-token".into(),
                            snapshot_id: "snapshot".into(),
                            object_kind: ObjectKind::DesktopSession,
                            expires_at: String::new(),
                        },
                        os: "macos".into(),
                        interactive_session_incarnation: "synthetic-original-marker".into(),
                        active_application: None,
                        active_application_name: None,
                        displays: Vec::new(),
                        display_list_error: None,
                    },
                ),
            )),
            image: None,
            document_preview: None,
            document_preview_page: None,
        };

        if read_name == "inspect_desktop_ui" {
            output.outcome = AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                    retirements: vec![],
                    application_token: None,
                    wait: None,
                    snapshot_id: "synthetic-original-marker".into(),
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: if concrete {
                            desk_diagnose_core::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION
                        } else {
                            "1"
                        }
                        .into(),
                    },
                    nodes: if concrete {
                        concrete_ui_nodes()
                    } else {
                        vec![]
                    },
                    application_state: None,
                    focus_node: None,
                    context_ancestors: Vec::new(),
                    context_edges: Vec::new(),
                    owner_selectable_windows: vec![],
                    truncated: false,
                }),
            ));
        }

        for chunk in chunk_bytes(
            &request.request_id,
            &serde_json::to_vec(&output).unwrap(),
            32,
        ) {
            let response = SignalingModel::new(
                "result",
                SignalingType::RemoteToolOutputUpdated,
                None,
                None,
                Some(serde_json::to_value(RemoteToolResponse::Chunk(chunk)).unwrap()),
                None,
            );
            socket
                .send(awc::ws::Message::Text(
                    serde_json::to_string(&response).unwrap().into(),
                ))
                .await
                .unwrap();
        }
    };
    let completed =
        tokio::time::timeout(scenario_timeout, async { tokio::join!(resume, peer) }).await;
    assert!(
        completed.is_ok(),
        "desktop resume failed: {:?}",
        sessions.read_snapshot(&run_id).await.unwrap()
    );
    completed.unwrap().0.unwrap();
    if concrete {
        let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
        let ui_request = snapshot.permission_requests.last().unwrap();
        assert_eq!(
            ui_request.items[0].tool_name,
            "execute_ui_actions",
            "{:?}",
            snapshot
                .messages
                .iter()
                .rev()
                .take(4)
                .map(|m| &m.text)
                .collect::<Vec<_>>()
        );
        if retained_history.is_some() {
            seed_command_history(&db, &run_id).await;
        }
        let listener = approve_in_dispatcher_task(
            &db,
            &sessions,
            &run_id,
            &ui_request.request_id,
            &registry,
            &inventory,
        )
        .await;
        let review = actix_web::rt::spawn(async move {
            capture_one_openai_request_with_reply(listener, move |body| {
                concrete_review_reply(body, approve_concrete)
            })
            .await
        });
        let (resume_connections, resume_db, resume_host, resume_run_id) = (
            connections.clone(),
            db.clone(),
            host.clone(),
            run_id.clone(),
        );
        let ui_permission_id = ui_request.request_id.clone();
        let ui_resume = actix_web::rt::spawn(async move {
            resume_after_permission_decision(
                resume_connections.clone(),
                resume_db.clone(),
                "concrete-resume".into(),
                if selectable {
                    String::new()
                } else {
                    resume_host
                },
                1,
                storage_device.into(),
                resume_run_id.clone(),
                ui_permission_id,
                AiAgentAsk {
                    client_timezone: "UTC".into(),
                    temporary_conversation: None,
                    question: "Inspect the desktop session".into(),
                    client_message_id: "ui-resume".into(),
                    conversation_id: Some(client_id.into()),
                    ..Default::default()
                },
            )
            .await;
            if goal_route {
                resume_latest_goal(&resume_connections, &resume_db, &resume_run_id).await;
            }
        });
        let native = async {
            if !approve_concrete {
                return;
            }
            let Some(Ok(awc::ws::Frame::Text(text))) = socket.next().await else {
                panic!("missing approved UI dispatch")
            };
            let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
            assert_eq!(frame.signaling_type, SignalingType::DispatchComputerAction);
            let wrapper: desk_agent_protocol::authz::AuthorizedControlPayload<serde_json::Value> =
                frame.get_data().unwrap();
            let plan: SealedComputerActionPlan = serde_json::from_value(wrapper.inner).unwrap();
            plan.validate().unwrap();
            assert_eq!(plan.actions.len(), 1);
            assert!(matches!(
                plan.actions[0].action,
                ComputerActionKind::UiInApplication {
                    action: UiSemanticAction::Select,
                    ..
                }
            ));
            let started = ComputerActionStarted {
                work_id: plan.work_id.clone(),
                action_request_id: plan.action_request_id.clone(),
                execution_generation: plan.execution_generation.clone(),
                disposition: ComputerActionStartDisposition::MayHaveStarted,
                executor_accepted: true,
                reason: None,
            };
            let completed = ComputerActionCompleted {
                work_id: plan.work_id,
                action_request_id: plan.action_request_id,
                execution_generation: plan.execution_generation.clone(),
                result: if verified_native {
                    ComputerActionResultClass::ChangedButUnverified
                } else {
                    ComputerActionResultClass::Failed
                },
                facts: vec![],
                message: Some(if verified_native {
                    serde_json::json!({
                        "status":"completed",
                        "execution_status":"dispatch_completed",
                        "verification_status":"unverified",
                        "completed_steps":1,
                        "checks":[{"step":1,"state":"matched"}]
                    })
                    .to_string()
                } else {
                    "synthetic native failure".into()
                }),
                output: None,
            };
            for (kind, data) in [
                (
                    SignalingType::ComputerActionStarted,
                    serde_json::to_value(started).unwrap(),
                ),
                (
                    SignalingType::ComputerActionCompleted,
                    serde_json::to_value(completed).unwrap(),
                ),
            ] {
                let frame = SignalingModel::new(
                    &plan.execution_generation,
                    kind,
                    None,
                    None,
                    Some(data),
                    None,
                );
                socket
                    .send(awc::ws::Message::Text(
                        serde_json::to_string(&frame).unwrap().into(),
                    ))
                    .await
                    .unwrap();
            }
        };
        let finished = tokio::time::timeout(scenario_timeout, async {
            tokio::join!(
                async {
                    ui_resume.await.unwrap();
                },
                native
            );
        })
        .await;
        assert!(
            finished.is_ok(),
            "concrete dispatch failed: {:?}",
            sessions.read_snapshot(&run_id).await.unwrap()
        );
        let reviewed = tokio::time::timeout(MODEL_IO_TIMEOUT, review).await;
        assert!(
            reviewed.is_ok(),
            "missing concrete review: {:?}",
            sessions
                .read_snapshot(&run_id)
                .await
                .unwrap()
                .unwrap()
                .messages
                .iter()
                .rev()
                .take(4)
                .map(|message| &message.text)
                .collect::<Vec<_>>()
        );
        let review_body: serde_json::Value =
            serde_json::from_slice(&reviewed.unwrap().unwrap()).unwrap();
        assert_eq!(review_body["max_tokens"], 128_000);
        let reviewer_input = review_body["messages"][1]["content"].as_str().unwrap();
        assert!(reviewer_input.contains("linked_observations"));
        assert!(reviewer_input.contains("Calendar"));
        assert!(!reviewer_input.contains("synthetic-original-marker"));
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        let reviews = crate::entity::agent_approval_review::Entity::find()
            .filter(crate::entity::agent_approval_review::Column::SourceKind.eq("concrete_call"))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(
            reviews[0].status,
            if approve_concrete {
                "approved"
            } else {
                "denied"
            }
        );
        assert!(reviews[0].provider_started_at_ms.is_some());
        if verified_native && approve_concrete {
            let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
            assert!(
                snapshot
                    .messages
                    .iter()
                    .any(|message| message.text.contains("dispatch_completed")
                        && message.text.contains("matched")),
                "the checked selection must reach the resumed model history"
            );
        }
        if same_turn_wait {
            let wait_snap = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
            let wait_perm = wait_snap.permission_requests.last().unwrap();
            assert_eq!(wait_perm.items[0].tool_name, "inspect_desktop_ui");
            assert_eq!(
                wait_perm.items[0].operation_scope,
                vec![desk_diagnose_core::permission_tools::UI_WAIT_OPERATION.to_string()]
            );
            let stored_row = crate::entity::agent_session::Entity::find()
                .filter(crate::entity::agent_session::Column::ConversationId.eq(&run_id))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let stored_session =
                PersistedAgentSession::decode_json(&stored_row.state_json).unwrap();
            assert!(
                stored_session
                    .awaiting_permission
                    .as_ref()
                    .is_some_and(|awaiting| !awaiting.prior_ui_writes.is_empty()),
                "second pause must retain prior_ui_writes from same-turn write"
            );
            sessions
                .decide_permission_request(
                    &run_id,
                    "1",
                    storage_device,
                    &wait_perm.request_id,
                    vec![PermissionDecisionItem {
                        item_id: wait_perm.items[0].item_id.clone(),
                        decision: PermissionItemDecision::Approve {
                            resource_scope: wait_perm.items[0].resource_scope.clone(),
                            operation_scope: wait_perm.items[0].operation_scope.clone(),
                            export_destinations: vec![],
                            max_uses: 1,
                        },
                    }],
                    crate::agent_session_store::PermissionGrantIssuanceContext {
                        surface:
                            desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                        registry: &registry,
                        inventory: &inventory,
                        readiness_revision: 1,
                        now_unix_ms: jiff::Timestamp::now().as_millisecond() as u64,
                        implicit_fresh_object_refs: &[],
                    },
                    &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                )
                .await
                .unwrap();
            let (wait_conn, wait_db, wait_host, wait_run, wait_req_id, wait_client) = (
                connections.clone(),
                db.clone(),
                host.clone(),
                run_id.clone(),
                wait_perm.request_id.clone(),
                client_id.to_owned(),
            );
            let wait_resume = actix_web::rt::spawn(async move {
                resume_after_permission_decision(
                    wait_conn,
                    wait_db,
                    "wait-resume".into(),
                    wait_host,
                    1,
                    storage_device.into(),
                    wait_run,
                    wait_req_id,
                    AiAgentAsk {
                        client_timezone: "UTC".into(),
                        temporary_conversation: None,
                        question: "Inspect the desktop session".into(),
                        client_message_id: "wait-resume".into(),
                        conversation_id: Some(wait_client),
                        ..Default::default()
                    },
                )
                .await;
            });
            let wait_edge = async {
                let Some(Ok(awc::ws::Frame::Text(wait_text))) = socket.next().await else {
                    panic!("missing same-turn conditional wait read after approved UI write");
                };
                let wait_frame: SignalingModel = serde_json::from_slice(&wait_text).unwrap();
                let wait_request: RemoteToolRequest = wait_frame.get_data().unwrap();
                assert!(matches!(
                    &wait_request.envelope.operation.input,
                    ReadContextInput {
                        kind: ContextKind::DesktopUiInspect(params)
                    } if params.wait.is_some()
                ));
                // A matched wait returns only the selected control, without its parent.
                let mut target = concrete_ui_nodes().pop().unwrap();
                target.parent_index = None;
                target.object_ref.snapshot_id = "same-turn-wait-snapshot".into();
                let wait_output = RemoteToolOutput {
                    outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(
                        desk_agent_protocol::ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                            retirements: vec![],
                            application_token: None,
                            wait: Some(UiWaitReport {
                                status: UiWaitStatus::Matched,
                                samples: 2,
                                visited_nodes: 2,
                                read_bytes: 128,
                            }),
                            snapshot_id: "same-turn-wait-snapshot".into(),
                            adapter: ComputerUseAdapterRef {
                                kind: ComputerUseAdapterKind::MacosAccessibility,
                                version:
                                    desk_diagnose_core::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION
                                        .into(),
                            },
                            nodes: vec![target],
                            application_state: None,
                            focus_node: None,
                            context_ancestors: Vec::new(),
                            context_edges: Vec::new(),
                            owner_selectable_windows: vec![],
                            truncated: false,
                        }),
                    )),
                    image: None,
                    document_preview: None,
                    document_preview_page: None,
                };
                for chunk in chunk_bytes(
                    &wait_request.request_id,
                    &serde_json::to_vec(&wait_output).unwrap(),
                    32,
                ) {
                    let response = SignalingModel::new(
                        "result",
                        SignalingType::RemoteToolOutputUpdated,
                        None,
                        None,
                        Some(serde_json::to_value(RemoteToolResponse::Chunk(chunk)).unwrap()),
                        None,
                    );
                    socket
                        .send(awc::ws::Message::Text(
                            serde_json::to_string(&response).unwrap().into(),
                        ))
                        .await
                        .unwrap();
                }
            };
            let wait_done = tokio::time::timeout(scenario_timeout, async {
                tokio::join!(
                    async {
                        wait_resume.await.unwrap();
                    },
                    wait_edge
                )
            })
            .await;
            assert!(
                wait_done.is_ok(),
                "conditional wait resume failed: {:?}",
                sessions.read_snapshot(&run_id).await.unwrap()
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(25), socket.next())
                .await
                .is_err(),
            "no additional UI operation may be dispatched"
        );
    }
    let bodies = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap();
    if concrete && !approve_concrete {
        let resumed = String::from_utf8_lossy(bodies.last().unwrap());
        assert!(!resumed.contains("Synthetic review of this exact action"));
        assert_eq!(
            resumed
                .matches("Verify the intended calendar control")
                .count(),
            1
        );
    }
    let repeated = usize::from(repeats);
    assert_eq!(
        bodies.len(),
        3 + repeated + usize::from(concrete) * (1 + repeated)
    );
    for body in &bodies {
        let request: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(request["max_tokens"], 128_000);
    }
    let model_body = String::from_utf8_lossy(&bodies[2 + repeated]);
    if read_name == "inspect_desktop_ui" {
        if concrete {
            assert!(model_body.contains(" n=2 cut=0"));
            assert!(model_body.contains("AXApplication") && model_body.contains("Button"));
            assert!(model_body.contains("+s"));
        } else {
            assert!(model_body.contains(" n=0 cut=0"));
            assert!(model_body.contains("No matching nodes in this scope."));
        }
        if same_turn_wait {
            let after_wait = String::from_utf8_lossy(bodies.last().unwrap());
            assert!(
                after_wait.contains(" n=1 cut=0 wait="),
                "{}",
                after_wait
                    .split("call-ui-wait")
                    .last()
                    .unwrap()
                    .chars()
                    .take(600)
                    .collect::<String>()
            );
            assert!(after_wait.contains("visited_nodes") && after_wait.contains("matched"));
            assert!(!after_wait.contains("same-turn-wait-snapshot"));
        }
        assert!(!model_body.contains("synthetic-original-marker"));
    } else {
        assert!(model_body.contains("DesktopSessionInspect"));
        assert!(!model_body.contains("synthetic-original-marker"));
        assert!(model_body.contains("s1"));
    }
    assert_eq!(
        latest_committed_answer(&sessions.read_snapshot(&run_id).await.unwrap().unwrap())
            .as_deref(),
        Some("object-read-complete")
    );
    let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
        .list_for_subject(&run_id, "1", "device")
        .await
        .unwrap();
    assert_eq!(
        grants.len(),
        if concrete {
            4 + usize::from(same_turn_wait)
        } else {
            1
        }
    );
    // The owner approves one use here; an automatic review keeps the server's
    // reusable read scope for a direct read, so one of its uses is consumed.
    let consumed = if automatic {
        desk_diagnose_core::permission_tools::MAX_REQUEST_USES - 1
    } else {
        0
    };
    assert!(
        grants.iter().any(|grant| {
            grant.tool_name == read_name
                && (!same_turn_wait
                    || grant.operation_scope
                        != vec![
                            desk_diagnose_core::permission_tools::UI_WAIT_OPERATION.to_string(),
                        ])
                && grant.remaining_uses == consumed
        }),
        "{grants:?}"
    );
    if same_turn_wait {
        assert!(
            grants.iter().any(|grant| {
                grant.tool_name == read_name
                    && grant.operation_scope
                        == vec![desk_diagnose_core::permission_tools::UI_WAIT_OPERATION.to_string()]
                    && grant.remaining_uses == 0
            }),
            "{grants:?}"
        );
    }
    if let Some(probe) = stack_probe {
        probe.assert_points(&["prepare", "tool_execute", "decode", "budget"]);
    }
    socket.send(awc::ws::Message::Close(None)).await.unwrap();
    drop(socket);
    map.write().await.clear();
    crate::test_server::stop_and_join(&handle, task).await;
    db.close().await.unwrap();
}

/// Keep the source budget, admission, provider I/O and durable decision in this
/// transport regression: a prompt-only test would miss a rejected delegation.
// Match the existing production approval-dispatch task boundary. Fixture futures
// must not remain on the synchronous stack of the operation being measured.
async fn approve_in_dispatcher_task(
    db: &crate::config::connection::DatabaseConnection,
    sessions: &crate::agent_session_store::SignalAgentSessionStore,
    run_id: &str,
    request_id: &str,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    inventory: &[desk_diagnose_core::capability_availability::CapabilityAvailability],
) -> Arc<TcpListener> {
    let (db, sessions, run_id, request_id, registry, inventory) = (
        db.clone(),
        sessions.clone(),
        run_id.to_owned(),
        request_id.to_owned(),
        registry.clone(),
        inventory.to_vec(),
    );
    actix_web::rt::spawn(async move {
        approve_with_independent_model(&db, &sessions, &run_id, &request_id, &registry, &inventory)
            .await
    })
    .await
    .unwrap()
}

async fn approve_with_independent_model(
    db: &crate::config::connection::DatabaseConnection,
    sessions: &crate::agent_session_store::SignalAgentSessionStore,
    run_id: &str,
    request_id: &str,
    registry: &desk_diagnose_core::provider_registry::ProviderRegistry,
    inventory: &[desk_diagnose_core::capability_availability::CapabilityAvailability],
) -> Arc<TcpListener> {
    use crate::config::ConfigConnection;
    use crate::entity::{agent_approval_review as review_row, agent_session as session_row};
    use desk_agent_protocol::capability_provider::ProductSurface;
    use desk_diagnose_core::approval_review::ApprovalEvidenceTrust;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};

    let row = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(run_id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let session = PersistedAgentSession::decode_json(&row.state_json).unwrap();
    assert!(
        session.delegation_group_id.is_some(),
        "exercise delegated review admission"
    );
    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let address = listener.local_addr().unwrap();
    let mut config = crate::approval_model_provider::ApprovalModelConfig {
        enabled: true,
        ..Default::default()
    };
    config.gateway.wire_protocol =
        Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions);
    config.gateway.model = Some("fake-reviewer".into());
    config.gateway.base_url = Some(format!("http://{address}"));
    config.gateway.api_key = Some("test-only-key".into());
    config.gateway.output_limit_field =
        desk_diagnose_core::model_profile::OutputLimitField::MaxTokens;
    config.gateway.runtime_max_output_tokens = 128_000;
    db.config_context()
        .update::<_, sea_orm::DbErr, _>(|file| {
            file.approval_gateway = config;
            Ok(Some(()))
        })
        .await
        .unwrap();
    let now_ms = || jiff::Timestamp::now().as_millisecond() as u64;
    crate::agent_approval_store::discover_default_review_roots(db, 0, 64, now_ms())
        .await
        .unwrap();
    let delegation =
        crate::agent_approval_store::load_latest_for_subject(db, run_id, "1", &session.device_id)
            .await
            .unwrap()
            .expect("default reviewer from original pending permission");
    assert!(delegation.is_system_default());
    let candidates = crate::agent_approval_store::prepare_permission_review_batch(
        db,
        run_id,
        "1",
        &session.device_id,
        request_id,
        desk_diagnose_core::approval_review::PendingRequestKind::Permission,
        registry,
        ProductSurface::OssPersonalOwner,
        1,
        now_ms(),
    )
    .await
    .unwrap();
    assert!(!candidates.is_empty());
    for candidate in &candidates {
        let owner_evidence = candidate
            .context
            .evidence
            .iter()
            .find(|entry| entry.trust == ApprovalEvidenceTrust::OwnerInstruction)
            .unwrap();
        let decision = serde_json::json!({
            "verdict": "approve", "reason_code": "within_scope",
            "reason": "The owner requested this desktop session read",
            "evidence_event_ids": [owner_evidence.event_id],
        });
        let mut malformed = decision.clone();
        malformed["type"] = serde_json::json!("json_object");
        let replies = [malformed, decision].map(|value| format!(
            "data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":32,\"completion_tokens\":2050}}}}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices":[{"delta":{"content":value.to_string()}}]}),
        ));
        let capture_listener = listener.clone();
        let capture = actix_web::rt::spawn(async move {
            let first =
                capture_one_openai_request_with_sse(capture_listener.clone(), &replies[0]).await;
            let second = capture_one_openai_request_with_sse(capture_listener, &replies[1]).await;
            [first, second]
        });
        let claim = crate::agent_approval_store::claim_permission_review(
            db,
            candidate,
            registry,
            ProductSurface::OssPersonalOwner,
            "test-review-lease",
            1,
            now_ms(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(claim.delegation_call.is_some());
        let response = tokio::time::timeout(
            MODEL_IO_TIMEOUT,
            crate::approval_reviewer::call_claimed_permission_review(db, candidate, &claim),
        )
        .await
        .unwrap()
        .unwrap();
        let [first, second] = capture.await.unwrap();
        let first: serde_json::Value = serde_json::from_slice(&first).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&second).unwrap();
        assert_eq!(first["max_tokens"], 128_000);
        assert_eq!(body["max_tokens"], 128_000);
        assert_eq!(first["messages"][1], body["messages"][1]);
        assert!(
            !first["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("SERVER FORMAT CORRECTION")
        );
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("SERVER FORMAT CORRECTION")
        );
        let attempts = crate::entity::agent_approval_attempt::Entity::find()
            .filter(
                crate::entity::agent_approval_attempt::Column::CandidateId
                    .eq(&candidate.candidate_id),
            )
            .all(db)
            .await
            .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_ne!(
            attempts[0].provider_receipt_id,
            attempts[1].provider_receipt_id
        );
        assert_eq!(attempts[0].usage_settlement_state.as_deref(), Some("known"));
        assert!(
            !attempts
                .iter()
                .find(|attempt| attempt.attempt_index == 1)
                .unwrap()
                .response_complete,
            "a valid response is committed with review settlement, not a separate write"
        );
        assert!(
            response.decision.is_some(),
            "the complete review must produce a decision"
        );
        let status = crate::agent_approval_store::settle_permission_review(
            db,
            candidate,
            &claim.lease_owner,
            claim.lease_epoch,
            response.decision.as_ref(),
            desk_diagnose_core::approval_review::reviewer_billed_tokens(response.usage),
            1,
            now_ms(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(status, "approved");
        let row = review_row::Entity::find()
            .filter(review_row::Column::CandidateId.eq(&candidate.candidate_id))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.provider_started_at_ms.is_some());
        assert!(row.provider_receipt_id.is_some());
        let recorded = crate::entity::agent_approval_attempt::Entity::find()
            .filter(
                crate::entity::agent_approval_attempt::Column::CandidateId
                    .eq(&candidate.candidate_id),
            )
            .filter(crate::entity::agent_approval_attempt::Column::AttemptIndex.eq(1))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert!(recorded.response_complete);
        let statistics: desk_diagnose_core::approval_observation::ReviewTracking =
            serde_json::from_str(row.statistics_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            statistics.snapshot.provider_started_at_ms,
            row.provider_started_at_ms
        );
    }
    db.config_context()
        .update::<_, sea_orm::DbErr, _>(|file| {
            file.approval_gateway.enabled = false;
            file.approval_gateway.configuration_revision += 1;
            file.approval_gateway.gateway.max_context_bytes = Some(16 * 1024);
            Ok(Some(()))
        })
        .await
        .unwrap();
    let restored = crate::agent_approval_store::prepare_permission_review_batch(
        db,
        run_id,
        "1",
        &session.device_id,
        request_id,
        desk_diagnose_core::approval_review::PendingRequestKind::Permission,
        registry,
        ProductSurface::OssPersonalOwner,
        1,
        now_ms(),
    )
    .await
    .unwrap();
    assert_eq!(
        restored, candidates,
        "recovery preserves the exact review selection despite configuration changes"
    );
    sessions
        .decide_permission_request_by_ai(
            crate::agent_session_store::PermissionDecisionSubject {
                conversation_id: run_id,
                actor_id: "1",
                device_id: &session.device_id,
            },
            request_id,
            &candidates,
            &[],
            crate::agent_session_store::PermissionGrantIssuanceContext {
                surface: ProductSurface::OssPersonalOwner,
                registry,
                inventory,
                readiness_revision: 1,
                now_unix_ms: now_ms(),
                implicit_fresh_object_refs: &[],
            },
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap();
    let current_row = session_row::Entity::find()
        .filter(session_row::Column::ConversationId.eq(run_id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let current = PersistedAgentSession::decode_json(&current_row.state_json).unwrap();
    let grants = crate::entity::agent_capability_grant::Entity::find()
        .filter(crate::entity::agent_capability_grant::Column::RunId.eq(run_id))
        .all(db)
        .await
        .unwrap();
    let txn = db.begin().await.unwrap();
    let mut checked = 0;
    for row in grants {
        let grant: desk_agent_protocol::capability_grant::CapabilityGrant =
            serde_json::from_str(&row.payload_json).unwrap();
        let desk_agent_protocol::capability_grant::CapabilityGrantIssuer::AiApproval(original) =
            &grant.issued_by
        else {
            continue;
        };
        if !candidates
            .iter()
            .any(|candidate| candidate.candidate_id == original.candidate_id)
        {
            continue;
        }
        let parent =
            crate::agent_approval_store::current_grant_parent_on(&txn, &current, &grant, now_ms())
                .await
                .unwrap();
        checked += 1;
        assert_eq!(
            &parent, original,
            "completed grants retain their approval version with the reviewer disabled"
        );
    }
    assert!(checked > 0);
    txn.rollback().await.unwrap();
    db.config_context()
        .update::<_, sea_orm::DbErr, _>(|file| {
            file.approval_gateway.enabled = true;
            file.approval_gateway.gateway.max_context_bytes = Some(131_072);
            Ok(Some(()))
        })
        .await
        .unwrap();
    listener
}

#[test]
fn desktop_permission_flow_fits_production_thread_stack() {
    std::thread::Builder::new()
        .name("desktop-permission-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new()
                .block_on(Box::pin(run_desktop_case(true, "inspect_desktop_ui")));
        })
        .unwrap()
        .join()
        .unwrap();
}

fn concrete_ui_nodes() -> Vec<UiNodeProjection> {
    [
        ("calendar", ObjectKind::Application, "AXApplication", None),
        ("button", ObjectKind::UiElement, "AXButton", Some(0)),
    ]
    .into_iter()
    .map(
        |(token, object_kind, role, parent_index)| UiNodeProjection {
            location: Default::default(),
            application_state: None,
            element_id: Some(token.into()),
            collapsed_children: 0,
            native_id: None,
            object_ref: ObjectRef {
                token: token.into(),
                snapshot_id: "ui-snapshot".into(),
                object_kind,
                expires_at: desk_utils::datetime::rfc3339(
                    jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5),
                ),
            },
            parent_index,
            role: role.into(),
            name: Some("Calendar".into()),
            value: None,
            is_protected: false,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            toggle_state: None,
            range: None,
            expansion: None,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            supported_actions: vec![UiSemanticActionKind::Select],
            ancestor_path: vec![],
        },
    )
    .collect()
}

pub(super) fn concrete_review_reply(body: &[u8], approve: bool) -> String {
    let request: serde_json::Value = serde_json::from_slice(body).unwrap();
    let prompt = request["messages"][1]["content"].as_str().unwrap();
    let candidate_json = prompt
        .split("<candidate_json>\n")
        .nth(1)
        .unwrap()
        .split("\n</candidate_json>")
        .next()
        .unwrap();
    let candidate: serde_json::Value = serde_json::from_str(candidate_json).unwrap();
    let owner = candidate["context"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["trust"] == "owner_instruction")
        .unwrap();
    let mut decision = serde_json::json!({"verdict":if approve {"approve"}else{"deny"},
        "reason_code":if approve {"within_scope"} else {"needs_owner"},"reason":"Synthetic review of this exact action",
        "evidence_event_ids":[owner["event_id"]]});
    if !approve {
        decision["feedback"] = serde_json::json!("Verify the intended calendar control");
    }
    format!(
        "data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":32,\"completion_tokens\":8}}}}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices":[{"delta":{"content":decision.to_string()}}]})
    )
}

#[test]
fn automatic_concrete_ui_review_fits_production_thread_stack() {
    std::thread::Builder::new()
        .name("concrete-ui-approval-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new().block_on(Box::pin(run_desktop_case_with_automatic(
                true,
                "inspect_desktop_ui",
                false,
                false,
                true,
                false,
                false,
            )));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn approved_concrete_ui_dispatch_and_completion_fit_production_thread_stack() {
    std::thread::Builder::new()
        .name("approved-concrete-ui-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new().block_on(Box::pin(run_desktop_case_with_automatic(
                true,
                "inspect_desktop_ui",
                false,
                false,
                true,
                true,
                false,
            )));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn verified_concrete_ui_completion_fits_production_thread_stack() {
    std::thread::Builder::new()
        .name("verified-concrete-ui-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new().block_on(Box::pin(run_desktop_case_with_automatic(
                true,
                "inspect_desktop_ui",
                false,
                false,
                true,
                true,
                true,
            )));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn seed_command_history(db: &crate::config::connection::DatabaseConnection, run_id: &str) {
    use crate::entity::agent_session as row;
    use desk_diagnose_core::{command_confirmation::CommandPolicyContext, dynamic_run::*};
    use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
    let stored = row::Entity::find()
        .filter(row::Column::ConversationId.eq(run_id))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let mut session = PersistedAgentSession::decode_json(&stored.state_json).unwrap();
    let policy = CommandPolicyContext {
        actor_id: session.actor_id.clone(),
        target_device_id: session.device_id.clone(),
        target_session_id: "synthetic-host:session-1".into(),
        policy_revision: session.policy_revision,
        admission_policy: desk_agent_protocol::authz::ExecAdmissionPolicy::OwnerInteractive,
        commands_enabled: true,
        max_risk: desk_agent_protocol::RiskLevel::Critical,
        available_shells: vec!["bash".into()],
        max_runtime_ms: 60_000,
        operator_templates: vec![],
        effective_blocklist: desk_agent_protocol::exec_policy::builtin_blocklist().to_vec(),
        policy_version: "synthetic:1".into(),
        exec_pty: false,
        exec_pty_elevation: false,
        directory_grants: desk_diagnose_core::file_scope::TrustedDirectoryGrants::from_session(
            &session,
            &session.device_id,
            jiff::Timestamp::now().as_millisecond() as u64,
        ),
        exec_sandbox: desk_diagnose_core::command_confirmation::DeviceExecSandbox::for_test(
            desk_agent_protocol::exec::ExecSandboxSupport::Supported,
            desk_agent_protocol::exec::ExecIdentity {
                elevated: false,
                system: false,
                root: false,
            },
            "linux",
        ),
    };
    let registry = ai_agent_provider_registry().with_command_policy(policy.clone());
    let capability = registry.capability_for_tool("exec_command").unwrap();
    let provider = registry
        .provider_for_capability(&capability.wire.capability_id)
        .unwrap();
    let txn = db.begin().await.unwrap();
    for index in 0..6 {
        let canonical = desk_diagnose_core::permission_tools::canonical_tool_permission_input_json(
            "exec_command",
            serde_json::json!({"shell":"bash", "command":"printf synthetic", "timeout_ms":1000}),
        )
        .unwrap();
        let confirmation = policy.prepare(&canonical, session.input_revision).unwrap();
        let item = GrantRequestItem {
            resource_scope: confirmation.resource_scope().unwrap(),
            command_confirmation: Some(confirmation),
            selected_device_target: None,
            launch_confirmation: None,
            skill_materialize_confirmation: None,
            item_id: "command".into(),
            provider_id: provider.wire.provider_id.clone(),
            tool_name: "exec_command".into(),
            expected_effect: capability.wire.effect,
            operation_scope: vec!["exec_command".into()],
            export_destinations: vec![],
            canonical_input_digest_sha256: Some(format!(
                "{:x}",
                Sha256::digest(canonical.as_bytes())
            )),
            canonical_input_json: Some(canonical),
            suggested_max_uses: 1,
            reason: "Synthetic retained command decision; no command is executed".into(),
        };
        session.permission_requests.insert(
            0,
            PermissionRequest {
                input_source: None,
                schema_version: PERMISSION_REQUEST_SCHEMA_VERSION,
                request_id: format!("historical-command-{index}"),
                input_revision: session.input_revision,
                state: PermissionRequestState::Denied,
                items: vec![item],
                created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                group: None,
            },
        );
        session.last_event_seq += 1;
        let event = PermissionDecidedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: format!("historical-command-decision-{index}"),
                run_id: run_id.into(),
                event_seq: session.last_event_seq,
                input_revision: session.input_revision,
                kind: AgentRunEventKind::PermissionDecided,
                correlation_id: Some(format!("historical-command-{index}")),
                source_envelope_ids: vec![],
                result_envelope_ids: vec![],
                created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            },
            request_id: format!("historical-command-{index}"),
            request_input_revision: session.input_revision,
            resulting_state: PermissionRequestState::Denied,
            items: vec![PermissionDecisionItem {
                item_id: "command".into(),
                decision: PermissionItemDecision::Deny,
            }],
            decision_source: PermissionDecisionSource::UserDecision,
        };
        session.record_permission_decision(&event).unwrap();
        crate::entity::agent_run_event::ActiveModel {
            event_id: Set(event.event.event_id.clone()),
            run_id: Set(run_id.into()),
            event_seq: Set(event.event.event_seq as i64),
            input_revision: Set(session.input_revision as i64),
            kind: Set(AgentRunEventKind::PermissionDecided.as_str().into()),
            correlation_id: Set(Some(event.request_id.clone())),
            source_envelope_ids_json: Set("[]".into()),
            result_envelope_ids_json: Set("[]".into()),
            payload_json: Set(serde_json::to_string(&event).unwrap()),
            payload_schema_version: Set(1),
            created_at: Set(desk_agent_data_store::datetime::utc_now()),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .unwrap();
    }
    session.version = stored.version + 1;
    let json = session.encode_json_for_storage().unwrap();
    PersistedAgentSession::decode_json(&json).unwrap();
    row::Entity::update_many()
        .set(row::ActiveModel {
            state_json: Set(json),
            version: Set(session.version),
            ..Default::default()
        })
        .filter(row::Column::Id.eq(stored.id))
        .exec(&txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

async fn resume_latest_goal(
    connections: &web::Data<SharedConnectionMap>,
    db: &crate::config::connection::DatabaseConnection,
    run_id: &str,
) {
    let goal = crate::agent_goal_store::load_for_subject(db, run_id, "1", "device")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(goal.state, desk_diagnose_core::goal::GoalState::Queued);
    let gate = crate::ai_agent_gate::global_ai_agent_gate();
    let outcome = resume_queued_goal(connections.clone(), db.clone(), &gate, goal)
        .await
        .unwrap();
    assert!(!matches!(outcome, LoopOutcome::TurnBusy));
}

fn isolated_history_stack(test: &str, route: HistoryRoute, approve_concrete: bool) {
    const CHILD: &str = "DESK_TEST_STACK_BYTES";
    if let Some(bytes) = std::env::var_os(CHILD) {
        let bytes: usize = bytes.to_str().unwrap().parse().unwrap();
        std::thread::Builder::new()
            .name("history-stack".into())
            .stack_size(bytes)
            .spawn(move || {
                actix_web::rt::System::new().block_on(Box::pin(run_desktop_history_case(
                    true,
                    "inspect_desktop_ui",
                    false,
                    false,
                    true,
                    approve_concrete,
                    true,
                    Some(route),
                    false,
                    false,
                )));
            })
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                format!("ai_agent_orchestrator::tests::desktop_permission::{test}"),
                "--exact".into(),
                "--nocapture".into(),
            ])
            .env(CHILD, bytes.to_string())
            .env_remove("RUST_MIN_STACK")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated history/UI approval regression failed on {bytes} bytes: {status}"
        );
    }
}

#[test]
fn command_history_ui_review_fits_stack() {
    isolated_history_stack(
        "command_history_ui_review_fits_stack",
        HistoryRoute::Permission,
        true,
    );
}
#[test]
fn goal_command_history_ui_review_fits_stack() {
    isolated_history_stack(
        "goal_command_history_ui_review_fits_stack",
        HistoryRoute::Goal,
        true,
    );
}

#[test]
fn denied_ui_review_with_command_history_fits_stack() {
    isolated_history_stack(
        "denied_ui_review_with_command_history_fits_stack",
        HistoryRoute::Permission,
        false,
    );
}

#[test]
fn same_turn_ui_write_and_conditional_wait_fits_small_stack() {
    const CHILD: &str = "DESK_TEST_STACK_BYTES";
    if let Some(bytes) = std::env::var_os(CHILD) {
        let bytes: usize = bytes.to_str().unwrap().parse().unwrap();
        std::thread::Builder::new()
            .name("same-turn-wait-stack".into())
            .stack_size(bytes)
            .spawn(move || {
                actix_web::rt::System::new().block_on(Box::pin(run_desktop_history_case(
                    true,
                    "inspect_desktop_ui",
                    false,
                    true,
                    true,
                    true,
                    true,
                    Some(HistoryRoute::Permission),
                    false,
                    true,
                )));
            })
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    for bytes in [1024 * 1024, 2 * 1024 * 1024] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "ai_agent_orchestrator::tests::desktop_permission::same_turn_ui_write_and_conditional_wait_fits_small_stack",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, bytes.to_string())
            .env_remove("RUST_MIN_STACK")
            .status()
            .unwrap();
        assert!(
            status.success(),
            "same-turn UI write + wait stack regression failed on {bytes} bytes: {status}"
        );
    }
}
