//! A worker's answer to a central request reaches only the upstream connection
//! that asked. Each upstream is modelled as a connection loop sees it: its own
//! connection channel plus its subscription to the shared broadcast lane, both
//! of which the loop writes to its WebSocket.
use super::super::tests::make_router_ctx;
use super::*;
use desk_agent_protocol::file_recovery::{
    FileRecoveryCommand, FileRecoveryFailure, FileRecoveryOutcome, FileRecoveryReply,
    FileRecoveryRequest, MANAGEMENT_GRANT,
};
use desk_agent_protocol::remote_tool::RemoteToolResponse;
use desk_ipc_protocol::message::{RemoteReadCompletedPayload, ServiceToWorker};
use tokio::sync::mpsc;

/// One upstream link as its connection loop sees it.
struct Upstream {
    ctx: RouterContext,
    connection_rx: mpsc::UnboundedReceiver<String>,
    broadcast_rx: broadcast::Receiver<String>,
}

impl Upstream {
    /// Everything this upstream's WebSocket would carry right now.
    fn written(&mut self) -> Vec<String> {
        let mut written = Vec::new();
        while let Ok(text) = self.connection_rx.try_recv() {
            written.push(text);
        }
        while let Ok(text) = self.broadcast_rx.try_recv() {
            written.push(text);
        }
        written
    }
}

/// The three upstream links of one host, derived from the shared context the
/// way `maintain_proxy_connection` derives each connection's context.
async fn upstreams(base: &RouterContext, outbound_tx: &broadcast::Sender<String>) -> Vec<Upstream> {
    use crate::daemon::pc_manager::AdmissionOrigin;
    let manager_link =
        crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry::default()
            .begin_link("manager-credential")
            .await;
    [
        (
            "local-signal",
            "ws://127.0.0.1:1/api/desk/signaling",
            AdmissionOrigin::Local,
            None,
        ),
        (
            "remote-signal",
            "wss://signal.example/api/desk/signaling",
            AdmissionOrigin::RemoteSignal,
            None,
        ),
        (
            "manager",
            "wss://manager.example/api/desk/signaling",
            AdmissionOrigin::Manager(manager_link.fingerprint()),
            Some(manager_link),
        ),
    ]
    .into_iter()
    .map(|(lane, url, admission_origin, manager_credential_link)| {
        let (connection_tx, connection_rx) = mpsc::unbounded_channel();
        Upstream {
            ctx: RouterContext {
                connection_tx: Some(connection_tx),
                file_recovery_authority: crate::daemon::file_recovery_authority::bind(
                    lane,
                    url,
                    &format!("{lane}-credential"),
                ),
                admission_origin,
                manager_credential_link,
                ..base.clone()
            },
            connection_rx,
            broadcast_rx: outbound_tx.subscribe(),
        }
    })
    .collect()
}

async fn host() -> (
    RouterContext,
    broadcast::Sender<String>,
    mpsc::UnboundedReceiver<ServiceToWorker>,
    String,
) {
    let (base, outbound_tx) = make_router_ctx().await;
    base.host_control_hub
        .remote_access_gate()
        .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::unlocked(1));
    let (worker_tx, worker_rx) = mpsc::unbounded_channel();
    base.worker_mgr.install_active_for_test(worker_tx).await;
    let audience = base
        .settings
        .write()
        .await
        .system
        .get_or_generate_client_id();
    (base, outbound_tx, worker_rx, audience)
}

fn manage_recovery(request_id: &str, audience: &str, grants: &[&str]) -> String {
    let wrapper = AuthorizedControlPayload {
        inner: FileRecoveryRequest {
            expected_authority: None,
            expected_os_user: None,
            command: FileRecoveryCommand::Query {
                conversation_id: None,
                after: None,
            },
        },
        authz: AuthorizationBlock {
            file_recovery_registration: None,
            version: desk_agent_protocol::authz::AUTHORIZATION_BLOCK_VERSION,
            scope: desk_agent_protocol::AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            orchestrator_grants: grants.iter().map(|grant| grant.to_string()).collect(),
            max_risk: desk_agent_protocol::RiskLevel::Low,
            exec_admission_policy: desk_agent_protocol::authz::ExecAdmissionPolicy::TemplateOnly,
            actor: desk_agent_protocol::authz::AuthzActor { user_id: Some(7) },
            device: desk_agent_protocol::authz::AuthzDevice { device_id: Some(2) },
            request_id: request_id.to_string(),
            session_id: None,
            expires_at: Some("2999-01-01T00:00:00Z".to_string()),
            issuer: "central".to_string(),
            audience: audience.to_string(),
            signature: None,
        },
    };
    serde_json::to_string(&SignalingModel::new(
        request_id,
        SignalingType::ManageFileRecovery,
        None,
        None,
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    ))
    .unwrap()
}

/// The worker's reply to a recovery request, carrying `marker` as package text.
fn recovery_reply(
    request_id: &str,
    marker: &str,
) -> desk_ipc_protocol::message::FileRecoveryReplyPayload {
    desk_ipc_protocol::message::FileRecoveryReplyPayload {
        request_id: request_id.to_string(),
        connection_id: None,
        reply: FileRecoveryReply {
            authority: "a".repeat(64),
            os_user: "501".into(),
            outcome: FileRecoveryOutcome::ExportChunk {
                package_revision: 1,
                total_size: marker.len() as u64,
                offset: 0,
                data_base64: marker.to_string(),
            },
        },
    }
}

/// Ask on `upstream` and return the request the worker received.
async fn ask_recovery(
    upstream: &Upstream,
    worker_rx: &mut mpsc::UnboundedReceiver<ServiceToWorker>,
    request_id: &str,
    audience: &str,
) -> desk_ipc_protocol::message::FileRecoveryRequestPayload {
    handle_inbound_signaling_text(
        manage_recovery(request_id, audience, &[MANAGEMENT_GRANT]),
        &upstream.ctx,
        false,
    )
    .await;
    match worker_rx.try_recv() {
        Ok(ServiceToWorker::ManageFileRecovery(payload)) => payload,
        other => panic!("recovery request expected, got {other:?}"),
    }
}

fn parse(text: &str) -> SignalingModel {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn a_recovery_reply_reaches_only_the_upstream_that_asked() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    for requester in 0..upstreams.len() {
        let request_id = uuid::Uuid::new_v4().to_string();
        let marker = format!("recovery-marker-{}", uuid::Uuid::new_v4());
        let delivered = ask_recovery(
            &upstreams[requester],
            &mut worker_rx,
            &request_id,
            &audience,
        )
        .await;
        assert_eq!(
            Some(delivered.authority.as_str()),
            upstreams[requester].ctx.file_recovery_authority.as_deref()
        );

        relay_file_recovery_managed(&base, recovery_reply(&request_id, &marker));

        for (index, upstream) in upstreams.iter_mut().enumerate() {
            let written = upstream.written();
            if index == requester {
                assert_eq!(written.len(), 1, "requester {requester}");
                let reply = parse(&written[0]);
                assert_eq!(reply.signaling_type, SignalingType::FileRecoveryManaged);
                assert_eq!(reply.request_id, request_id);
                assert!(written[0].contains(&marker));
            } else {
                assert!(
                    written.iter().all(|text| !text.contains(&marker)),
                    "upstream {index} received the reply owed to {requester}"
                );
                assert!(written.is_empty(), "upstream {index}");
            }
        }
        // The route was consumed: a repeated reply goes nowhere.
        relay_file_recovery_managed(&base, recovery_reply(&request_id, &marker));
        assert!(
            upstreams
                .iter_mut()
                .all(|upstream| upstream.written().is_empty())
        );
    }
}

#[tokio::test]
async fn a_late_recovery_reply_for_an_ended_connection_is_dropped() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    let marker = format!("recovery-marker-{}", uuid::Uuid::new_v4());
    ask_recovery(&upstreams[0], &mut worker_rx, &request_id, &audience).await;

    // The requesting connection ends: its loop and context are gone.
    let ended = upstreams.remove(0);
    drop(ended);

    relay_file_recovery_managed(&base, recovery_reply(&request_id, &marker));
    for upstream in &mut upstreams {
        assert!(upstream.written().is_empty());
    }
    assert!(base.reply_routes.take(&request_id).is_none());
}

#[tokio::test]
async fn a_second_upstream_cannot_claim_a_pending_recovery_reply() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    let marker = format!("recovery-marker-{}", uuid::Uuid::new_v4());
    ask_recovery(&upstreams[0], &mut worker_rx, &request_id, &audience).await;

    handle_inbound_signaling_text(
        manage_recovery(&request_id, &audience, &[MANAGEMENT_GRANT]),
        &upstreams[2].ctx,
        false,
    )
    .await;
    assert!(
        worker_rx.try_recv().is_err(),
        "the duplicate reached the worker"
    );
    let refused = upstreams[2].written();
    assert_eq!(refused.len(), 1);
    let refused: FileRecoveryReply = parse(&refused[0]).get_data().unwrap();
    assert!(matches!(
        refused.outcome,
        FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::InvalidRequest
        }
    ));

    relay_file_recovery_managed(&base, recovery_reply(&request_id, &marker));
    assert!(upstreams[0].written()[0].contains(&marker));
    assert!(upstreams[1].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}

#[tokio::test]
async fn a_refused_recovery_request_is_answered_only_to_its_upstream() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(
        manage_recovery(&request_id, &audience, &["ai.agent"]),
        &upstreams[1].ctx,
        false,
    )
    .await;
    assert!(worker_rx.try_recv().is_err());
    let written = upstreams[1].written();
    assert_eq!(written.len(), 1);
    let reply = parse(&written[0]);
    assert_eq!(reply.request_id, request_id);
    let reply: FileRecoveryReply = reply.get_data().unwrap();
    assert!(matches!(
        reply.outcome,
        FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::Unauthorized
        }
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}

fn remote_read_frame(request_id: &str) -> String {
    use desk_agent_protocol::*;
    let envelope = AgentEnvelope {
        protocol_version: ProtocolVersion::default(),
        request_id: RequestId(request_id.into()),
        parent_task_id: None,
        target: TargetRef::default(),
        actor: ActorRef {
            actor_type: ActorType::System,
            actor_id: "central".into(),
        },
        caller: CallerRef {
            caller_type: CallerType::AiModel,
            model_provider: None,
            model_name: None,
            adapter: None,
        },
        scope: AgentScope {
            granted: vec![Capability::SystemInfo],
            expires_at: None,
            policy_name: None,
        },
        operation: AgentOperation {
            risk_hint: None,
            input: OperationInput::ReadContext(ReadContextInput {
                kind: ContextKind::SystemInfo(SystemInfoParams::default()),
            }),
        },
        audit: AuditMeta {
            approval_id: None,
            reason: None,
        },
    };
    let request = remote_tool::RemoteToolRequest {
        request_id: request_id.to_string(),
        tool_call_id: "call".into(),
        envelope: envelope.try_into().unwrap(),
    };
    serde_json::to_string(
        &SignalingModel::new_request(SignalingType::InvokeRemoteTool, None, Some(&request))
            .unwrap(),
    )
    .unwrap()
}

/// The `RemoteToolOutputUpdated` responses among `written`.
fn read_responses(written: &[String]) -> Vec<RemoteToolResponse> {
    written
        .iter()
        .map(|text| parse(text))
        .filter(|model| model.signaling_type == SignalingType::RemoteToolOutputUpdated)
        .map(|model| model.get_data().unwrap())
        .collect()
}

/// ServiceDaemon: the session worker reads, and its result streams back to the
/// upstream that asked.
#[tokio::test]
async fn a_session_worker_read_reaches_only_the_upstream_that_asked() {
    use base64::Engine as _;
    let (mut base, outbound_tx, mut worker_rx, _) = host().await;
    base.remote_read = Some(signaling_router::RemoteReadExecutor::SessionWorker);
    base.settings.write().await.ai_agent.enabled = true;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    for requester in 0..upstreams.len() {
        let request_id = uuid::Uuid::new_v4().to_string();
        let marker = format!("read-marker-{}", uuid::Uuid::new_v4());
        handle_inbound_signaling_text(
            remote_read_frame(&request_id),
            &upstreams[requester].ctx,
            false,
        )
        .await;
        assert!(matches!(
            worker_rx.try_recv(),
            Ok(ServiceToWorker::InvokeRemoteRead(payload)) if payload.request_id == request_id
        ));

        relay_remote_read_completed(
            &base,
            RemoteReadCompletedPayload {
                request_id: request_id.clone(),
                result: desk_ipc_protocol::message::RemoteReadResult::Output(
                    marker.clone().into_bytes(),
                ),
            },
        );

        for (index, upstream) in upstreams.iter_mut().enumerate() {
            let written = upstream.written();
            if index == requester {
                let responses = read_responses(&written);
                assert_eq!(responses.len(), written.len());
                let [RemoteToolResponse::Chunk(chunk)] = responses.as_slice() else {
                    panic!("one chunk expected, got {responses:?}");
                };
                assert_eq!(chunk.request_id, request_id);
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&chunk.payload_b64)
                    .unwrap();
                assert_eq!(bytes, marker.as_bytes());
            } else {
                assert!(
                    written.is_empty(),
                    "upstream {index} received a read for {requester}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_late_session_worker_read_for_an_ended_connection_is_dropped() {
    let (mut base, outbound_tx, mut worker_rx, _) = host().await;
    base.remote_read = Some(signaling_router::RemoteReadExecutor::SessionWorker);
    base.settings.write().await.ai_agent.enabled = true;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[1].ctx, false).await;
    assert!(worker_rx.try_recv().is_ok());
    drop(upstreams.remove(1));

    relay_remote_read_completed(
        &base,
        RemoteReadCompletedPayload {
            request_id: request_id.clone(),
            result: desk_ipc_protocol::message::RemoteReadResult::Output(b"late".to_vec()),
        },
    );
    for upstream in &mut upstreams {
        assert!(upstream.written().is_empty());
    }
}

/// Default / DeskServer: the read runs in this process and its result goes
/// straight back on the asking connection.
#[tokio::test]
async fn an_in_process_read_reaches_only_the_upstream_that_asked() {
    let (mut base, outbound_tx, _worker_rx, _) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let agent = Arc::new(LocalDeviceAgent::with_settings(
        base.settings.clone().into_inner(),
    ));
    base.remote_read = Some(signaling_router::RemoteReadExecutor::InProcess(Arc::new(
        crate::agent_adapter::remote_read::EdgeReadInvoker::new(
            agent,
            Arc::new(RegexRedactor::new()),
            base.settings.clone().into_inner(),
        ),
    )));
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    for requester in 0..upstreams.len() {
        let request_id = uuid::Uuid::new_v4().to_string();
        handle_inbound_signaling_text(
            remote_read_frame(&request_id),
            &upstreams[requester].ctx,
            false,
        )
        .await;
        for (index, upstream) in upstreams.iter_mut().enumerate() {
            let written = upstream.written();
            if index == requester {
                let responses = read_responses(&written);
                assert!(!responses.is_empty());
                assert_eq!(responses.len(), written.len());
                assert!(
                    responses
                        .iter()
                        .all(|response| response.request_id() == request_id)
                );
                assert!(
                    responses
                        .iter()
                        .any(|response| matches!(response, RemoteToolResponse::Chunk(c) if c.last)),
                    "{responses:?}"
                );
            } else {
                assert!(
                    written.is_empty(),
                    "upstream {index} received a read for {requester}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_refused_read_is_answered_only_to_its_upstream() {
    let (base, outbound_tx, _worker_rx, _) = host().await;
    // AI Agent is off by default: the read is refused before it runs.
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[2].ctx, false).await;
    let responses = read_responses(&upstreams[2].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)] if error.request_id == request_id
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[1].written().is_empty());
}
