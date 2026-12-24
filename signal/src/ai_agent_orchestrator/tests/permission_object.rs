//! Actual input, permission persistence, resumed model and chunked object read.
use super::*;
use crate::remote_tool_edge::SignalRemoteToolObserver;
use desk_agent_protocol::ai_agent::{AiAgentContextUpdate, AiAgentObjectContextOperation};
use desk_agent_protocol::computer_use::*;
use desk_agent_protocol::remote_tool::{RemoteToolOutput, RemoteToolRequest, RemoteToolResponse};
use desk_agent_protocol::{AgentOutcome, Capability, ContextKind, ReadContextInput};
use desk_diagnose_core::{
    chunk::chunk_bytes,
    dynamic_run::{PermissionDecisionItem, PermissionItemDecision},
};
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
use desk_signal_facade::{
    model::{
        auth_context::AuthContext, connection::ConnectionModel, signal::RemoteDeskTypeEnum,
        version::VersionInfo,
    },
    service::RemoteToolObserver,
};
use futures_util::{SinkExt, StreamExt};
use sea_orm::{ColumnTrait, QueryFilter};
use std::{sync::Arc, time::Duration};
mod scheduled;

pub(super) fn tool_reply(name: &str, arguments: serde_json::Value) -> String {
    tool_reply_with_id(&format!("call-{name}"), name, arguments)
}

/// A direct call that pauses for approval and its later re-issue need distinct ids.
pub(super) fn tool_reply_with_id(id: &str, name: &str, arguments: serde_json::Value) -> String {
    let delta = serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}}]});
    format!(
        "data: {delta}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":5,\"completion_tokens\":2}}}}\n\ndata: [DONE]\n\n"
    )
}

#[actix_web::test]
async fn original_input_permission_decision_resumes_model_and_reads_original_object() {
    run_case(None, ResumeMode::Direct).await;
}

#[actix_web::test]
// A changed model of the gateway family resumes like the original one.
async fn changed_object_input_subject_or_decision_cannot_resume_or_read() {
    for change in ["expired", "new_input", "subject", "decision"] {
        run_case(Some(change), ResumeMode::Direct).await;
    }
}

#[actix_web::test]
async fn stale_readiness_or_legacy_input_cannot_restore_object_read_authority() {
    for change in ["readiness", "legacy", "denied"] {
        run_case(Some(change), ResumeMode::Direct).await;
    }
}

#[actix_web::test]
async fn scanner_recovers_committed_decision_once_with_original_model_and_object_read() {
    Box::pin(run_case(None, ResumeMode::Scan)).await;
}

#[actix_web::test]
async fn scanner_rechecks_original_object_and_input_before_resuming() {
    for change in ["expired", "new_input"] {
        run_case(Some(change), ResumeMode::Scan).await;
    }
}

#[actix_web::test]
async fn periodic_executor_discovers_a_committed_decision_without_controller_wakeup() {
    run_case(None, ResumeMode::Loop).await;
}

#[actix_web::test]
async fn live_document_permission_resume_reads_the_frozen_target_over_real_transport() {
    for mode in [ResumeMode::Direct, ResumeMode::Scan] {
        Box::pin(run_case_with_live(None, mode, true)).await;
    }
}

#[actix_web::test]
async fn live_readiness_rotation_after_grant_fails_closed_without_device_read() {
    run_case_with_live(Some("live_target"), ResumeMode::Direct, true).await;
}

#[actix_web::test]
async fn changed_live_worker_selection_model_or_input_cannot_resume() {
    for change in ["live_worker", "live_withdraw", "model", "new_input"] {
        run_case_with_live(Some(change), ResumeMode::Direct, true).await;
    }
}

#[actix_web::test]
async fn a_live_target_change_during_read_prevents_content_from_reaching_the_model() {
    run_case_with_live(Some("live_after"), ResumeMode::Direct, true).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeMode {
    Direct,
    Scan,
    Loop,
    Scheduled,
    ScheduledScan,
    ScheduledLoop,
}

async fn run_case(change: Option<&str>, mode: ResumeMode) {
    Box::pin(run_case_with_live(change, mode, false)).await;
}

#[inline(never)]
fn run_case_with_live(
    change: Option<&str>,
    mode: ResumeMode,
    live: bool,
) -> std::pin::Pin<Box<impl std::future::Future<Output = ()> + '_>> {
    Box::pin(run_case_with_live_inner(change, mode, live))
}

async fn run_case_with_live_inner(change: Option<&str>, mode: ResumeMode, live: bool) {
    let scanner = matches!(mode, ResumeMode::Scan | ResumeMode::Loop);
    let directory = tempfile::tempdir().unwrap();
    let url = if scanner {
        format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("resume.db").display()
        )
    } else {
        "sqlite::memory:".into()
    };
    let db = crate::config::test_support::Database::connect(&url)
        .await
        .unwrap();
    crate::db::initialize_schema(&db).await.unwrap();
    crate::device_code_store::get_or_create(&db, "device")
        .await
        .unwrap();
    crate::ai_agent_gate::enable_test_host();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = crate::model_provider::ModelProviderConfig {
        wire_protocol: Some(desk_diagnose_core::model_profile::WireProtocol::OpenAiChatCompletions),
        model: Some("fake-model".into()),
        base_url: Some(format!("http://{address}")),
        api_key: Some("test-only-key".into()),
        max_context_bytes: Some(131_072),
        ..Default::default()
    };
    crate::model_provider::save(&db, config).await.unwrap();
    let registry = ai_agent_provider_registry();
    let read_name = if live {
        "inspect_live_document"
    } else {
        "read_terminal_output"
    };
    let capability = registry.capability_for_tool(read_name).unwrap();
    let mut replies = vec![
        // The direct read pauses as its own approval request.
        // The direct read pauses as its own approval request; once approved
        // the server runs it, so the model answers next without repeating it.
        tool_reply_with_id("call-proposal", read_name, serde_json::json!({})),
        "data: {\"choices\":[{\"delta\":{\"content\":\"object-read-complete\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into(),
    ];
    if matches!(
        change,
        Some("readiness" | "legacy" | "live_after" | "live_target" | "scheduled_revoke")
    ) {
        replies[1] = replies[1].replace("object-read-complete", "object-read-unavailable");
    }
    // A scheduled continuation claims the decision instead of the approval
    // resume: the wait is closed and the model calls the read again.
    if matches!(
        mode,
        ResumeMode::Scheduled | ResumeMode::ScheduledScan | ResumeMode::ScheduledLoop
    ) {
        replies.insert(1, tool_reply(read_name, serde_json::json!({})));
    }
    if !live {
        replies.remove(0);
    }
    let answer_index = replies.len() - 1;
    let expect_title = !matches!(
        mode,
        ResumeMode::Scheduled | ResumeMode::ScheduledScan | ResumeMode::ScheduledLoop
    );
    let capture = actix_web::rt::spawn(async move {
        let mut bodies = Vec::new();
        let mut title = None;
        for (index, reply) in replies.into_iter().enumerate() {
            if index == answer_index && expect_title {
                let (answer, naming) = capture_openai_answer_with_title(&listener, &reply).await;
                bodies.push(answer);
                title = Some(naming);
            } else {
                bodies.push(capture_one_openai_request_with_sse(&listener, &reply).await);
            }
        }
        (bodies, title)
    });
    let map = Arc::new(SharedConnectionMap::new_oss());
    let pending = crate::remote_tool_edge::global_remote_tool_pending();
    let observer = Arc::new(SignalRemoteToolObserver::new(pending.clone()));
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
        let notify = server_notify.clone();
        actix_web::App::new().route(
            "/edge",
            actix_web::web::get().to(
                move |request: actix_web::HttpRequest, payload: actix_web::web::Payload| {
                    let map = map.clone();
                    let host = host.clone();
                    let observer = observer.clone();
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
                                                revision: 1,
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
    let live_reference = ObjectRef {
        token: "original-live-document".into(),
        snapshot_id: "live-snapshot".into(),
        object_kind: ObjectKind::Document,
        expires_at: (now
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                5,
            )))
        .to_rfc3339(),
    };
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
                os: if live { "macos" } else { "fixture" }.into(),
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
                capabilities: vec![ComputerUseCapabilityReadiness {
                    capability: if live {
                        Capability::DocumentLiveInspect
                    } else {
                        Capability::TerminalOutputRead
                    },
                    adapter: ComputerUseAdapterRef {
                        kind: if live {
                            ComputerUseAdapterKind::IworkPages
                        } else {
                            ComputerUseAdapterKind::Terminal
                        },
                        version: if live {
                            desk_diagnose_core::ai_agent::IWORK_ADAPTER_VERSION
                        } else {
                            "1"
                        }
                        .into(),
                    },
                    supported: true,
                    ready: true,
                    reason: None,
                }],
                context_references: if live {
                    vec![ComputerUseContextReference {
                        capability: Capability::DocumentLiveInspect,
                        object_ref: live_reference.clone(),
                    }]
                } else {
                    vec![]
                },
            },
            desk_agent_data_store::datetime::from_database(now).unwrap(),
        )
        .unwrap();
    let connections = web::Data::from(map.clone());
    let client_id = "permission-object";
    let run_id = derive_conversation_key("1", "device", Some(client_id), "unused");
    if live {
        update_context(
            connections.clone(),
            db.clone(),
            "select-live-transport".into(),
            "controller".into(),
            host.clone(),
            1,
            "device".into(),
            AiAgentContextUpdate {
                conversation_target:
                    desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
                conversation_id: client_id.into(),
                client_request_id: "select-live".into(),
                selected_capability_ids: vec![capability.wire.capability_id.clone()],
            },
        )
        .await;
    }
    let reference = ObjectRef {
        token: "original-terminal".into(),
        snapshot_id: "worker".into(),
        object_kind: ObjectKind::TerminalOutput,
        expires_at: (now
            + desk_agent_data_store::datetime::database_interval(jiff::SignedDuration::from_mins(
                5,
            )))
        .to_rfc3339(),
    };
    let sessions = crate::agent_session_store::SignalAgentSessionStore::new(db.clone())
        .with_client_metadata(Some(client_id.into()), AgentSessionSurface::AiAgent);
    // The real input controller starts an independent task. Keep this large
    // multi-phase fixture off the production input driver's poll stack too.
    let initial = tokio::time::timeout(
        MODEL_IO_TIMEOUT,
        actix_web::rt::spawn(run_turn_inner(
            connections.clone(),
            db.clone(),
            "first".into(),
            "controller".into(),
            host.clone(),
            1,
            "device".into(),
            AiAgentAsk {
                client_timezone: "UTC".into(),
                temporary_conversation: None,
                question: "Read only my selected terminal output".into(),
                client_message_id: "original-user".into(),
                conversation_id: Some(client_id.into()),
                terminal_output_ref: (!live).then(|| reference.clone()),
                selected_capability_ids: if live {
                    vec![capability.wire.capability_id.clone()]
                } else {
                    vec![]
                },
                ..Default::default()
            },
            None,
        )),
    );
    let mut terminal_holder = None;
    if !live {
        let Some(Ok(awc::ws::Frame::Text(text))) =
            tokio::time::timeout(MODEL_IO_TIMEOUT, socket.next())
                .await
                .unwrap()
        else {
            panic!("missing metadata-only pin")
        };
        let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
        let request: RemoteToolRequest = frame.get_data().unwrap();
        let ContextKind::TerminalOutputSelection(TerminalOutputSelection::Pin {
            reference: pinned,
            selection_id,
        }) = request.envelope.operation.input.kind
        else {
            panic!("expected terminal pin")
        };
        assert_eq!(pinned, reference);
        terminal_holder = Some(selection_id.clone());
        assert_eq!(
            request.envelope.caller.caller_type,
            desk_agent_protocol::CallerType::Human
        );
        let output = RemoteToolOutput {
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(
                desk_agent_protocol::ReadContextOutput::TerminalOutputSelected(selection_id),
            )),
            image: None,
            document_preview: None,
            document_preview_page: None,
        };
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
    }
    let initial = initial.await;
    assert!(
        initial.is_ok(),
        "initial turn timed out: {:?}",
        sessions.read_snapshot(&run_id).await.unwrap()
    );
    initial.unwrap().unwrap();
    let snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    assert_eq!(snapshot.permission_requests.len(), 1, "{snapshot:?}");
    if !live {
        assert!(snapshot.context_attachments.is_empty());
        assert!(
            crate::entity::model_egress_receipt::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), socket.next())
                .await
                .is_err()
        );
    }
    let request = &snapshot.permission_requests[0];
    let scheduled_run = if matches!(
        mode,
        ResumeMode::Scheduled | ResumeMode::ScheduledScan | ResumeMode::ScheduledLoop
    ) {
        Some(scheduled::wait_for_permission(&db, &run_id, &request.request_id).await)
    } else {
        None
    };
    // A later attachment is not part of the input awaiting this decision.
    let later_reference = ObjectRef {
        token: "later-unselected-window".into(),
        object_kind: ObjectKind::Window,
        ..reference.clone()
    };
    apply_object_context_update(
        db.clone(),
        1,
        "device".into(),
        &AiAgentObjectContextUpdate {
            conversation_target:
                desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
            conversation_id: client_id.into(),
            client_request_id: "attach-later".into(),
            operation: AiAgentObjectContextOperation::AttachWindow {
                object_ref: later_reference,
                display_summary: "not selected for the original input".into(),
            },
        },
    )
    .await
    .unwrap();
    let (registry, inventory, _, _) = current_capability_projection(
        &db,
        connections.as_ref(),
        Some(&host),
        ModelCapabilities { image_input: false },
    )
    .await;
    sessions
        .decide_permission_request(
            &run_id,
            "1",
            "device",
            &request.request_id,
            vec![PermissionDecisionItem {
                item_id: request.items[0].item_id.clone(),
                decision: if change == Some("denied") {
                    PermissionItemDecision::Deny
                } else {
                    PermissionItemDecision::Approve {
                        resource_scope: request.items[0].resource_scope.clone(),
                        operation_scope: request.items[0].operation_scope.clone(),
                        export_destinations: vec![],
                        max_uses: 1,
                    }
                },
            }],
            crate::agent_session_store::PermissionGrantIssuanceContext {
                surface: desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner,
                registry: &registry,
                inventory: &inventory,
                readiness_revision: 1,
                now_unix_ms: jiff::Timestamp::now().as_millisecond() as u64,
                implicit_fresh_object_refs: if live {
                    std::slice::from_ref(&live_reference)
                } else {
                    &[]
                },
            },
            &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        )
        .await
        .unwrap();
    let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
        .list_for_subject(&run_id, "1", "device")
        .await
        .unwrap();
    if change == Some("denied") {
        assert!(grants.is_empty());
    } else {
        assert_eq!(grants.len(), 1);
        assert_eq!(
            grants[0].resource_scope,
            desk_diagnose_core::capability_grant::fresh_object_resource_scope(
                std::slice::from_ref(if live { &live_reference } else { &reference })
            )
        );
    }
    let executor = crate::permission_resume_executor::SignalPermissionResumeExecutor::new(
        if scanner {
            crate::config::test_support::Database::connect(&url)
                .await
                .unwrap()
        } else {
            db.clone()
        },
        connections.clone(),
        std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
            desk_agent_protocol::ai_agent::AiAgentSettings {
                revision: 1,
                enabled: true,
            },
        )),
    );
    if scanner {
        let original = map.write().await.remove(&host).unwrap();
        assert_eq!(executor.scan_once(0).await.unwrap().attempted, 0);
        map.write().await.insert(host.clone(), original.clone());
        let mut duplicate = original.clone();
        duplicate.lifecycle = Default::default();
        std::sync::Arc::make_mut(&mut duplicate.model).connection_id = format!("duplicate-{host}");
        map.write()
            .await
            .insert(duplicate.model.connection_id.clone(), duplicate);
        assert_eq!(executor.scan_once(0).await.unwrap().attempted, 0);
        map.write().await.remove(&format!("duplicate-{host}"));
        // The OSS registry keeps one current connection per device, so the
        // duplicate replaced the original; restore it as a live connection.
        let mut restored = original;
        restored.lifecycle = Default::default();
        map.write().await.insert(host.clone(), restored);
        let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
        let ready = cache
            .get_fresh(&host, jiff::Timestamp::now())
            .unwrap()
            .readiness;
        cache.remove_connection(&host);
        assert_eq!(executor.scan_once(0).await.unwrap().attempted, 0);
        cache.update(&host, ready, jiff::Timestamp::now()).unwrap();
        let row = crate::entity::agent_permission_resume::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "pending");
    }
    let resume = || {
        Box::pin(async {
            if let Some(scheduled_run) = &scheduled_run {
                if matches!(mode, ResumeMode::ScheduledScan | ResumeMode::ScheduledLoop) {
                    let executor = crate::schedule_executor::SignalScheduleExecutor::new(
                        db.clone(),
                        connections.clone(),
                        std::sync::Arc::new(crate::ai_agent_gate::AiAgentGate::new(
                            desk_agent_protocol::ai_agent::AiAgentSettings {
                                enabled: true,
                                revision: 1,
                            },
                        )),
                    );
                    if mode == ResumeMode::ScheduledLoop {
                        let runner = actix_web::rt::spawn(executor.clone().run());
                        let completed = tokio::time::timeout(SCENARIO_TIMEOUT, async {
                            loop {
                                let work = crate::entity::agent_schedule_run::Entity::find()
                                    .filter(
                                        crate::entity::agent_schedule_run::Column::RunId
                                            .eq(scheduled_run),
                                    )
                                    .one(&db)
                                    .await
                                    .unwrap()
                                    .unwrap();
                                if work.failure_accounted {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        })
                        .await;
                        runner.abort();
                        let _ = runner.await;
                        completed.unwrap();
                    } else {
                        let scan_a = executor.clone();
                        let scan_b = executor.clone();
                        let (first, second) = tokio::join!(
                            actix_web::rt::spawn(async move { scan_a.scan_once(0).await }),
                            actix_web::rt::spawn(async move { scan_b.scan_once(0).await }),
                        );
                        let (first, second) = (first.unwrap(), second.unwrap());
                        let (first, second) = (first.unwrap(), second.unwrap());
                        assert_eq!(first.settled + second.settled, 1);
                        assert_eq!(first.needs_reconciliation + second.needs_reconciliation, 0);
                    }
                    assert_eq!(executor.scan_once(0).await.unwrap().scanned, 0);
                    let work = crate::entity::agent_schedule_run::Entity::find()
                        .filter(crate::entity::agent_schedule_run::Column::RunId.eq(scheduled_run))
                        .one(&db)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(work.status, "succeeded");
                    assert_eq!(work.attempt, 1);
                    return;
                }
                let gate = crate::ai_agent_gate::AiAgentGate::new(
                    desk_agent_protocol::ai_agent::AiAgentSettings {
                        enabled: true,
                        revision: 1,
                    },
                );
                assert!(
                    claim_scheduled_permission(
                        connections.as_ref(),
                        &db,
                        &crate::ai_agent_gate::AiAgentGate::default(),
                        scheduled_run,
                        90
                    )
                    .await
                    .is_err()
                );
                let original_host = map.write().await.remove(&host).unwrap();
                assert!(
                    claim_scheduled_permission(connections.as_ref(), &db, &gate, scheduled_run, 90)
                        .await
                        .is_err()
                );
                map.write()
                    .await
                    .insert(host.clone(), original_host.clone());
                let duplicate = format!("{host}-duplicate");
                let mut duplicate_host = original_host.clone();
                duplicate_host.lifecycle = Default::default();
                map.write().await.insert(duplicate.clone(), duplicate_host);
                assert!(
                    claim_scheduled_permission(connections.as_ref(), &db, &gate, scheduled_run, 90)
                        .await
                        .is_err()
                );
                map.write().await.remove(&duplicate);
                // The OSS registry keeps one current connection per device, so the
                // duplicate replaced the original; restore it as a live connection.
                let mut restored = original_host;
                restored.lifecycle = Default::default();
                map.write().await.insert(host.clone(), restored);
                let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
                let cached = cache.get_fresh(&host, jiff::Timestamp::now()).unwrap();
                cache.remove_connection(&host);
                assert!(
                    claim_scheduled_permission(connections.as_ref(), &db, &gate, scheduled_run, 90)
                        .await
                        .is_err()
                );
                cache
                    .update(&host, cached.readiness, jiff::Timestamp::now())
                    .unwrap();
                let prepared =
                    claim_scheduled_permission(connections.as_ref(), &db, &gate, scheduled_run, 90)
                        .await
                        .unwrap();
                assert!(
                    claim_scheduled_permission(connections.as_ref(), &db, &gate, scheduled_run, 90)
                        .await
                        .is_err()
                );
                let epoch = prepared.claimed.run.lease_epoch;
                let token = prepared.claimed.session.lease_token;
                if change == Some("scheduled_revoke") {
                    crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
                        .revoke(
                            &grants[0].grant_id,
                            "1",
                            "device",
                            jiff::Timestamp::now().as_millisecond() as u64,
                            "owner revoked",
                        )
                        .await
                        .unwrap();
                }
                let continuation_connections = connections.clone();
                let continuation_db = db.clone();
                let outcome = actix_web::rt::spawn(async move {
                    resume_scheduled_turn(
                        continuation_connections,
                        continuation_db,
                        &gate,
                        prepared.target_connection_id,
                        prepared.claimed,
                        90,
                    )
                    .await
                })
                .await
                .unwrap()
                .unwrap();
                let LoopOutcome::Answered(answer) = outcome else {
                    panic!("scheduled read must finish with an answer")
                };
                let settled = crate::schedule_store::ScheduleStore::new(db.clone())
                    .finish_answered_continuation(
                        crate::schedule_store::ContinuationLease {
                            owner: 1,
                            run_id: scheduled_run,
                            node_id: "oss-scheduler",
                            run_epoch: epoch,
                            session_token: token,
                        },
                        &answer,
                    )
                    .await
                    .unwrap();
                assert_eq!(settled.status, "succeeded");
                assert_eq!(settled.attempt, 1);
                return;
            }
            if mode == ResumeMode::Loop {
                let runner = actix_web::rt::spawn(executor.clone().run());
                let settled = tokio::time::timeout(SCENARIO_TIMEOUT, async {
                    loop {
                        let row = crate::entity::agent_permission_resume::Entity::find()
                            .one(&db)
                            .await
                            .unwrap()
                            .unwrap();
                        if row.state == "settled" {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await;
                runner.abort();
                let _ = runner.await;
                settled.unwrap();
                return;
            }
            if scanner {
                let scan_a = executor.clone();
                let scan_b = executor.clone();
                let (first, second) = tokio::join!(
                    actix_web::rt::spawn(async move { scan_a.scan_once(0).await }),
                    actix_web::rt::spawn(async move { scan_b.scan_once(0).await }),
                );
                let (first, second) = (first.unwrap(), second.unwrap());
                first.unwrap();
                second.unwrap();
                return;
            }
            // Match the HTTP controller's task boundary: the fixture's large poll
            // frame must not remain on the production continuation's call stack.
            actix_web::rt::spawn(resume_after_permission_decision(
                connections.clone(),
                db.clone(),
                format!("permission-resume-{}", request.request_id),
                host.clone(),
                if change == Some("subject") { 8 } else { 1 },
                "device".into(),
                run_id.clone(),
                if change == Some("decision") {
                    "missing-decision".into()
                } else {
                    request.request_id.clone()
                },
                AiAgentAsk {
                    client_timezone: "UTC".into(),
                    temporary_conversation: None,
                    question: "UNTRUSTED REPLAY TEXT".into(),
                    client_message_id: "unused".into(),
                    // Exercise the mobile session-only continuation and do not supply current selections.
                    conversation_id: None,
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
        })
    };

    if matches!(change, Some("readiness" | "legacy" | "denied")) {
        if change == Some("readiness") {
            let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
            let mut readiness = cache
                .get_fresh(&host, jiff::Timestamp::now())
                .unwrap()
                .readiness;
            readiness.revision += 1;
            cache
                .update(&host, readiness, jiff::Timestamp::now())
                .unwrap();
        } else if change == Some("legacy") {
            use sea_orm::{ActiveModelTrait, ColumnTrait, QueryFilter, Set};
            let row = crate::entity::agent_run_event::Entity::find()
                .filter(crate::entity::agent_run_event::Column::EventId.eq("original-user"))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            let mut payload: serde_json::Value = serde_json::from_str(&row.payload_json).unwrap();
            payload.as_object_mut().unwrap().remove("read_context");
            let mut row: crate::entity::agent_run_event::ActiveModel = row.into();
            row.payload_json = Set(payload.to_string());
            row.payload_schema_version = Set(1);
            row.update(&db).await.unwrap();
        }
        tokio::time::timeout(MODEL_IO_TIMEOUT, resume())
            .await
            .unwrap();
        assert!(
            crate::entity::model_egress_receipt::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .is_empty()
        );
        capture.abort();
        // No content may be requested. A durable failure can dispose only of
        // the original holder, even if the cleanup receipt never arrives.
        let mut released = false;
        if let Ok(frame) = tokio::time::timeout(Duration::from_millis(25), socket.next()).await {
            let Some(Ok(awc::ws::Frame::Text(text))) = frame else {
                panic!("unexpected frame after {change:?}")
            };
            let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
            assert_eq!(frame.signaling_type, SignalingType::InvokeRemoteTool);
            let request: RemoteToolRequest = frame.get_data().unwrap();
            let ContextKind::TerminalOutputSelection(TerminalOutputSelection::Release {
                selection_id,
            }) = request.envelope.operation.input.kind
            else {
                panic!("unexpected device read after {change:?}")
            };
            assert_eq!(Some(selection_id), terminal_holder);
            released = true;
            assert!(
                tokio::time::timeout(Duration::from_millis(25), socket.next())
                    .await
                    .is_err()
            );
        }
        if change == Some("denied") {
            assert!(released, "a denied input must release its holder");
        }
        let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .list_for_subject(&run_id, "1", "device")
            .await
            .unwrap();
        if change == Some("denied") {
            assert!(grants.is_empty());
        } else {
            assert_eq!(grants[0].remaining_uses, 1);
        }
        socket.send(awc::ws::Message::Close(None)).await.unwrap();
        drop(socket);
        map.write().await.clear();
        crate::test_server::stop_and_join(&handle, task).await;
        db.close().await.unwrap();
        return;
    }
    if matches!(change, Some("scheduled_revoke" | "scheduled_terminal")) {
        tokio::time::timeout(MODEL_IO_TIMEOUT, resume())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), socket.next())
                .await
                .is_err()
        );
        let (bodies, title) = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bodies.len(), answer_index + 1);
        assert!(title.is_none());
        assert!(
            bodies
                .iter()
                .all(|body| !String::from_utf8_lossy(body).contains("synthetic-original-marker"))
        );
        let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .list_for_subject(&run_id, "1", "device")
            .await
            .unwrap();
        assert_eq!(grants[0].remaining_uses, 1);
        assert_eq!(
            grants[0].revoked_at_unix_ms.is_some(),
            change == Some("scheduled_revoke")
        );
        socket.send(awc::ws::Message::Close(None)).await.unwrap();
        drop(socket);
        map.write().await.clear();
        crate::test_server::stop_and_join(&handle, task).await;
        db.close().await.unwrap();
        return;
    }
    if let Some(change) = change.filter(|change| *change != "live_after") {
        match change {
            "live_target" => {
                // Rotation after issuance changes readiness_revision, so the old
                // grant is stale even though the durable frozen target remains
                // the only target that a future freshly-authorized call may use.
                let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
                let mut current = cache
                    .get_fresh(&host, jiff::Timestamp::now())
                    .unwrap()
                    .readiness;
                current.revision += 1;
                current.context_references[0].object_ref.token = "other-live-document".into();
                cache
                    .update(&host, current, jiff::Timestamp::now())
                    .unwrap();
            }
            "live_worker" => {
                let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
                let mut current = cache
                    .get_fresh(&host, jiff::Timestamp::now())
                    .unwrap()
                    .readiness;
                current.revision += 1;
                current.interactive_session_incarnation = "other-worker".into();
                cache
                    .update(&host, current, jiff::Timestamp::now())
                    .unwrap();
            }
            "model" => {
                let mut config = crate::model_provider::load(&db).await.unwrap();
                config.model = Some("different-model".into());
                config.profile_revision += 1;
                crate::model_provider::save(&db, config).await.unwrap();
            }
            "live_withdraw" => {
                // Exercise the production 638 path after permission was granted.
                // The durable grant remains a historical authorization fact, but
                // withdrawing the live selection must invalidate the frozen input
                // before any resumed model call or device read can occur.
                update_context(
                    connections.clone(),
                    db.clone(),
                    "withdraw-live-transport".into(),
                    "offline-controller".into(),
                    host.clone(),
                    1,
                    "device".into(),
                    AiAgentContextUpdate {
                        conversation_target:
                            desk_agent_protocol::ai_agent::AiAgentConversationTarget::FixedDevice,
                        conversation_id: client_id.into(),
                        client_request_id: "withdraw-live".into(),
                        selected_capability_ids: vec![],
                    },
                )
                .await;
            }
            "expired" => {
                use sea_orm::{ActiveModelTrait, Set};
                let row = crate::entity::agent_run_event::Entity::find()
                    .filter(crate::entity::agent_run_event::Column::EventId.eq("original-user"))
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap();
                let mut payload: serde_json::Value =
                    serde_json::from_str(&row.payload_json).unwrap();
                payload["read_context"]["terminal_outputs"][0]["expires_at_unix_ms"] = 1.into();
                let mut row: crate::entity::agent_run_event::ActiveModel = row.into();
                row.payload_json = Set(payload.to_string());
                row.update(&db).await.unwrap();
            }
            "new_input" => {
                let destination = crate::model_provider::load(&db)
                    .await
                    .unwrap()
                    .destination_identity()
                    .unwrap();
                crate::agent_run_event_store::SignalAgentRunEventStore::new(db.clone())
                    .append_user_followup(&crate::agent_run_event_store::AppendUserFollowupParams {
                        target_refs: Vec::new(),
                        client_timezone: "UTC".into(),
                        temporary_conversation: None,
                        event_id: "new-input".into(),
                        run_id: run_id.clone(),
                        client_conversation_id: Some(client_id.into()),
                        actor_id: "1".into(),
                        device_id: "device".into(),
                        surface: AgentSessionSurface::AiAgent,
                        policy_revision:
                            desk_diagnose_core::agent_policy::PERSONAL_AGENT_POLICY_REVISION,
                        current_scope: snapshot.scope_snapshot.clone(),
                        read_context: Some(crate::agent_run_event_store::ReadContextSelection {
                            external_issues: Vec::new(),
                            external_issue_sources: Vec::new(),
                            tool_names: vec![],
                            expires_at: None,
                            terminal_outputs: Vec::new(),
                            object_attachments: vec![],
                            live_targets: vec![],
                        }),
                        message: model_bound_user_message(
                            "new-input".into(),
                            "A new requirement".into(),
                            destination,
                        )
                        .unwrap(),
                        created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                        entered_secret_refs: Vec::new(),
                        upload_ids: Vec::new(),
                        explicit_skills: Vec::new(),
                        device_upload_inputs: Vec::new(),
                        verified_device_uploads: Vec::new(),
                    })
                    .await
                    .unwrap();
            }
            "subject" | "decision" => {}
            _ => panic!("unknown negative case"),
        }
        let before = crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(MODEL_IO_TIMEOUT, resume())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), socket.next())
                .await
                .is_err(),
            "{change}: unexpected device read"
        );
        let receipt_count = crate::entity::model_egress_receipt::Entity::find()
            .all(&db)
            .await
            .unwrap()
            .len();
        let after = crate::entity::agent_session::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        if change == "live_target" {
            assert_ne!(after, before, "{change}: stale status was not reported");
            let (bodies, title) = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(bodies.len(), answer_index + 1);
            assert!(title.is_some());
            assert_eq!(
                receipt_count,
                bodies.len() + usize::from(title.is_some()),
                "{change}: stale grant flow changed"
            );
            assert!(
                bodies.iter().all(
                    |body| !String::from_utf8_lossy(body).contains("synthetic-original-marker")
                )
            );
            let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
                .list_for_subject(&run_id, "1", "device")
                .await
                .unwrap();
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].remaining_uses, 1);
            assert_eq!(
                latest_committed_answer(&sessions.read_snapshot(&run_id).await.unwrap().unwrap())
                    .as_deref(),
                Some("object-read-unavailable")
            );
        } else {
            assert_eq!(
                receipt_count,
                usize::from(live),
                "{change}: unexpected model request"
            );
            assert_eq!(after, before, "{change}: unexpected resume mutation");
            capture.abort();
            let _ = capture.await;
        }
        if change == "live_withdraw" {
            let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
                .list_for_subject(&run_id, "1", "device")
                .await
                .unwrap();
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].remaining_uses, 1);
        }
        socket.send(awc::ws::Message::Close(None)).await.unwrap();
        drop(socket);
        map.write().await.clear();
        crate::test_server::stop_and_join(&handle, task).await;
        db.close().await.unwrap();
        return;
    }
    let peer = async {
        let Some(Ok(awc::ws::Frame::Text(text))) = socket.next().await else {
            panic!("missing object read")
        };
        let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
        assert_eq!(frame.signaling_type, SignalingType::InvokeRemoteTool);
        let request: RemoteToolRequest = frame.get_data().unwrap();
        if live {
            let ReadContextInput {
                kind: ContextKind::DocumentLiveInspect(read),
            } = &request.envelope.operation.input
            else {
                panic!("wrong live read")
            };
            assert_eq!(read.target.as_ref(), Some(&live_reference));
        } else {
            let ReadContextInput {
                kind: ContextKind::TerminalOutputInspect(read),
            } = &request.envelope.operation.input
            else {
                panic!("wrong read")
            };
            assert_eq!(read.roots.as_slice(), std::slice::from_ref(&reference));
            assert_eq!(read.selection_ids.as_slice(), terminal_holder.as_slice());
            assert!(read.max_bytes <= 32 * 1024);
        }
        let output = RemoteToolOutput {
            outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(if live {
                desk_agent_protocol::ReadContextOutput::DocumentLiveInspect(
                    LiveDocumentInspectOutput {
                        snapshot_id: live_reference.snapshot_id.clone(),
                        adapter: ComputerUseAdapterRef {
                            kind: ComputerUseAdapterKind::IworkPages,
                            version: desk_diagnose_core::ai_agent::IWORK_ADAPTER_VERSION.into(),
                        },
                        projection: LiveDocumentProjection::Document {
                            document: live_reference.clone(),
                            body_text: "synthetic-original-marker".into(),
                            body_sha256: "a".repeat(64),
                        },
                        batch_source: None,
                    },
                )
            } else {
                desk_agent_protocol::ReadContextOutput::TerminalOutputInspect(
                    TerminalOutputInspectOutput {
                        entries: vec![
                            desk_agent_protocol::computer_use::TerminalOutputProjection {
                                snapshot_id: reference.snapshot_id.clone(),
                                display_summary: "selected output".into(),
                                content: "synthetic-original-marker".into(),
                                redaction_count: 0,
                                recent_tail: true,
                                source_truncated: false,
                                read_truncated: false,
                                truncated: false,
                            },
                        ],
                        truncated: false,
                    },
                )
            })),
            image: None,
            document_preview: None,
            document_preview_page: None,
        };
        if change == Some("live_after") {
            let cache = crate::computer_use_readiness::global_computer_use_readiness_cache();
            let mut current = cache
                .get_fresh(&host, jiff::Timestamp::now())
                .unwrap()
                .readiness;
            current.revision += 1;
            current.context_references[0].object_ref.token = "changed-during-read".into();
            cache
                .update(&host, current, jiff::Timestamp::now())
                .unwrap();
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
        if !live {
            let Some(Ok(awc::ws::Frame::Text(text))) = socket.next().await else {
                panic!("missing release")
            };
            let frame: SignalingModel = serde_json::from_slice(&text).unwrap();
            let request: RemoteToolRequest = frame.get_data().unwrap();
            let ContextKind::TerminalOutputSelection(TerminalOutputSelection::Release {
                selection_id,
            }) = request.envelope.operation.input.kind
            else {
                panic!("expected terminal release")
            };
            assert_eq!(Some(&selection_id), terminal_holder.as_ref());
            let output = RemoteToolOutput {
                outcome: AgentOutcome::Ok(desk_agent_protocol::OperationOutput::ReadContext(
                    desk_agent_protocol::ReadContextOutput::TerminalOutputSelected(selection_id),
                )),
                image: None,
                document_preview: None,
                document_preview_page: None,
            };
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
        }
    };
    let completed =
        tokio::time::timeout(SCENARIO_TIMEOUT, async { tokio::join!(resume(), peer) }).await;
    assert!(
        completed.is_ok(),
        "resume/read timed out: {:?}",
        sessions.read_snapshot(&run_id).await.unwrap().map(|s| s
            .messages
            .into_iter()
            .map(|m| (m.role, m.text))
            .collect::<Vec<_>>())
    );
    let (bodies, title) = tokio::time::timeout(MODEL_IO_TIMEOUT, capture)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bodies.len(), answer_index + 1);
    assert_eq!(title.is_some(), expect_title);
    assert_eq!(
        String::from_utf8_lossy(&bodies[answer_index]).contains("synthetic-original-marker"),
        change != Some("live_after")
    );
    assert!(
        !bodies
            .iter()
            .any(|body| String::from_utf8_lossy(body).contains("UNTRUSTED REPLAY TEXT"))
    );
    if !live {
        let first = String::from_utf8_lossy(&bodies[0]);
        assert!(
            first.contains(desk_diagnose_core::chat::UNTRUSTED_OUTPUT_OPEN),
            "{first}"
        );
        assert!(!first.contains("original-terminal"));
    }
    let final_snapshot = sessions.read_snapshot(&run_id).await.unwrap().unwrap();
    assert_eq!(final_snapshot.input_revision, 1);
    assert_eq!(
        latest_committed_answer(&final_snapshot).as_deref(),
        Some(if change == Some("live_after") {
            "object-read-unavailable"
        } else {
            "object-read-complete"
        })
    );
    assert!(
        !final_snapshot
            .messages
            .iter()
            .any(desk_diagnose_core::permission_resume::is_resume_control_message,)
    );
    let durable = crate::entity::agent_session::Entity::find()
        .filter(crate::entity::agent_session::Column::ConversationId.eq(&run_id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let durable =
        desk_diagnose_core::session::PersistedAgentSession::decode_json(&durable.state_json)
            .unwrap();
    // A released call's own result continues the request with no resume
    // bridge; a scheduled continuation keeps its bridge and a repeated call.
    assert_eq!(
        durable
            .conversation
            .iter()
            .any(desk_diagnose_core::permission_resume::is_permission_resume_message),
        answer_index > 1
    );
    assert_eq!(
        durable
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref()
                == Some(request.items[0].item_id.as_str()))
            .count(),
        1
    );
    if scanner {
        let before = crate::entity::model_egress_receipt::Entity::find()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(before.len(), bodies.len() + usize::from(title.is_some()));
        assert!(before.iter().all(|call| call.state == "succeeded"));
        assert_eq!(executor.scan_once(0).await.unwrap().scanned, 0);
        assert_eq!(
            crate::entity::model_egress_receipt::Entity::find()
                .all(&db)
                .await
                .unwrap(),
            before
        );
        let row = crate::entity::agent_permission_resume::Entity::find()
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "settled");
        let grants = crate::capability_grant_store::SignalCapabilityGrantStore::new(db.clone())
            .list_for_subject(&run_id, "1", "device")
            .await
            .unwrap();
        assert_eq!(grants[0].remaining_uses, 0);
    }
    socket.send(awc::ws::Message::Close(None)).await.unwrap();
    drop(socket);
    map.write().await.clear();
    crate::test_server::stop_and_join(&handle, task).await;
    db.close().await.unwrap();
}

#[test]
fn permission_scanner_fits_production_thread_stack() {
    std::thread::Builder::new()
        .name("permission-scanner-stack".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            actix_web::rt::System::new().block_on(Box::pin(run_case(None, ResumeMode::Loop)));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn apply_object_context_update(
    db: DatabaseConnection,
    actor_user_id: i32,
    device: String,
    update: &AiAgentObjectContextUpdate,
) -> Result<(), AgentError> {
    let actor = actor_user_id.to_string();
    let run = derive_conversation_key(&actor, &device, Some(&update.conversation_id), "");
    let destination = crate::model_provider::load(&db)
        .await
        .unwrap()
        .destination_identity()
        .unwrap();
    crate::agent_session_store::SignalAgentSessionStore::new(db)
        .with_client_metadata(
            Some(update.conversation_id.clone()),
            AgentSessionSurface::AiAgent,
        )
        .update_object_context(&crate::agent_session_store::UpdateObjectContext {
            run_id: run,
            actor_id: actor,
            device_id: device,
            update: update.clone(),
            destination: Some(destination),
            created_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
        })
        .await
        .map(|_| ())
}
