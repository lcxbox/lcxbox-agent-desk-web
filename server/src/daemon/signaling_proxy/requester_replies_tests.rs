//! A worker's answer to a central request reaches only the upstream connection
//! that asked. Each upstream is modelled as a connection loop sees it: its own
//! connection channel plus its subscription to the shared broadcast lane, both
//! of which the loop writes to its WebSocket.
use super::super::tests::make_router_ctx;
use super::*;
use crate::daemon::worker_manager::WorkerIncarnation;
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

/// A host whose remote access is unlocked, with one active worker.
async fn host() -> (
    RouterContext,
    broadcast::Sender<String>,
    mpsc::UnboundedReceiver<ServiceToWorker>,
    String,
) {
    let host = locked_host().await;
    host.0
        .host_control_hub
        .remote_access_gate()
        .initialize_from_store(crate::daemon::remote_access::RemoteAccessState::unlocked(1));
    host
}

/// A host as it starts: remote access is locked until its stored state is read.
async fn locked_host() -> (
    RouterContext,
    broadcast::Sender<String>,
    mpsc::UnboundedReceiver<ServiceToWorker>,
    String,
) {
    let (base, outbound_tx) = make_router_ctx().await;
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
/// `request_id` is the dispatch id the worker received.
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
        assert_ne!(
            delivered.request_id, request_id,
            "dispatched under its own id"
        );

        relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, &marker));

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
        relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, &marker));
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
    let delivered = ask_recovery(&upstreams[0], &mut worker_rx, &request_id, &audience).await;

    // The requesting connection ends: its loop and context are gone.
    let ended = upstreams.remove(0);
    drop(ended);

    relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, &marker));
    for upstream in &mut upstreams {
        assert!(upstream.written().is_empty());
    }
    assert!(
        base.worker_mgr
            .reply_routes()
            .take(&delivered.request_id)
            .is_none()
    );
}

/// The central's id is reused after the first requester's connection ended (a
/// retry after reconnecting, or another upstream). The first dispatch's late
/// reply must not complete the new request.
#[tokio::test]
async fn a_late_recovery_reply_never_completes_a_newer_request_with_the_same_id() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    let old_marker = format!("old-marker-{}", uuid::Uuid::new_v4());
    let new_marker = format!("new-marker-{}", uuid::Uuid::new_v4());
    let old = ask_recovery(&upstreams[0], &mut worker_rx, &request_id, &audience).await;
    drop(upstreams.remove(0));
    let new = ask_recovery(&upstreams[1], &mut worker_rx, &request_id, &audience).await;
    assert_ne!(old.request_id, new.request_id);

    relay_file_recovery_managed(&base, recovery_reply(&old.request_id, &old_marker));
    assert!(
        upstreams
            .iter_mut()
            .all(|upstream| upstream.written().is_empty())
    );

    relay_file_recovery_managed(&base, recovery_reply(&new.request_id, &new_marker));
    let written = upstreams[1].written();
    assert_eq!(written.len(), 1);
    assert_eq!(parse(&written[0]).request_id, request_id);
    assert!(written[0].contains(&new_marker));
    assert!(!written[0].contains(&old_marker));
    assert!(upstreams[0].written().is_empty());
}

fn retired(incarnation: WorkerIncarnation) -> crate::daemon::worker_manager::RetiredWorker {
    crate::daemon::worker_manager::RetiredWorker {
        worker_key: None,
        incarnation,
    }
}

/// The worker a recovery went to is replaced before it answers: the requester
/// learns the worker is gone, the id is free again, and nobody else hears.
#[tokio::test]
async fn a_retired_worker_ends_its_unanswered_recovery_requests() {
    let (base, outbound_tx, _, audience) = host().await;
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let worker = base.worker_mgr.install_active_for_test(worker_tx).await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    let delivered = ask_recovery(&upstreams[2], &mut worker_rx, &request_id, &audience).await;

    // Another worker instance ending does not touch this dispatch.
    end_for_retired_worker(
        &base,
        &retired(WorkerIncarnation::for_test(worker.get() + 1000)),
    );
    assert!(
        upstreams
            .iter_mut()
            .all(|upstream| upstream.written().is_empty())
    );

    end_for_retired_worker(&base, &retired(worker));
    let written = upstreams[2].written();
    assert_eq!(written.len(), 1);
    let reply = parse(&written[0]);
    assert_eq!(reply.signaling_type, SignalingType::FileRecoveryManaged);
    assert_eq!(reply.request_id, request_id);
    let reply: FileRecoveryReply = reply.get_data().unwrap();
    assert_eq!(
        Some(reply.authority.as_str()),
        upstreams[2].ctx.file_recovery_authority.as_deref()
    );
    assert!(matches!(
        reply.outcome,
        FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::WorkerUnavailable
        }
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[1].written().is_empty());

    // Its backlog finds nothing, and the id can be asked again.
    relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, "late"));
    assert!(
        upstreams
            .iter_mut()
            .all(|upstream| upstream.written().is_empty())
    );
    ask_recovery(&upstreams[2], &mut worker_rx, &request_id, &audience).await;
}

/// While remote access is locked a recovery request is refused with its typed
/// failure, which the central's waiter accepts, and only to the asking upstream.
#[tokio::test]
async fn a_locked_host_refuses_recovery_only_to_the_upstream_that_asked() {
    let (base, outbound_tx, mut worker_rx, audience) = locked_host().await;
    assert!(base.host_control_hub.remote_access_gate().is_locked());
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(
        manage_recovery(&request_id, &audience, &[MANAGEMENT_GRANT]),
        &upstreams[0].ctx,
        false,
    )
    .await;
    assert!(worker_rx.try_recv().is_err());
    let written = upstreams[0].written();
    assert_eq!(written.len(), 1);
    let reply = parse(&written[0]);
    assert_eq!(reply.signaling_type, SignalingType::FileRecoveryManaged);
    assert_eq!(reply.request_id, request_id);
    assert!(
        reply
            .response_state
            .as_ref()
            .is_some_and(|state| state.is_success())
    );
    let reply: FileRecoveryReply = reply.get_data().unwrap();
    assert!(matches!(
        reply.outcome,
        FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::Unauthorized
        }
    ));
    assert!(upstreams[1].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}

#[tokio::test]
async fn a_second_upstream_cannot_claim_a_pending_recovery_reply() {
    let (base, outbound_tx, mut worker_rx, audience) = host().await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    let marker = format!("recovery-marker-{}", uuid::Uuid::new_v4());
    let delivered = ask_recovery(&upstreams[0], &mut worker_rx, &request_id, &audience).await;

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

    relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, &marker));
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

/// A Default / DeskServer read executor reading in this process; `hold`
/// keeps every read waiting until it is given a permit.
fn in_process_reads(
    base: &mut RouterContext,
    hold: Option<Arc<tokio::sync::Semaphore>>,
) -> Arc<crate::agent_adapter::remote_read::EdgeReadInvoker> {
    let agent = Arc::new(LocalDeviceAgent::with_settings(
        base.settings.clone().into_inner(),
    ));
    let mut invoker = crate::agent_adapter::remote_read::EdgeReadInvoker::new(
        agent,
        Arc::new(RegexRedactor::new()),
        base.settings.clone().into_inner(),
    );
    invoker.hold = hold;
    let invoker = Arc::new(invoker);
    base.remote_read = Some(signaling_router::RemoteReadExecutor::InProcess(
        invoker.clone(),
    ));
    invoker
}

/// Wait until every in-process read task has ended.
async fn reads_finished(invoker: &crate::agent_adapter::remote_read::EdgeReadInvoker) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while invoker.reads_running() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the reads finish");
}

/// The responses to an in-process read, which arrive from the read's own task:
/// everything up to and including the last chunk or an error.
async fn await_read_responses(upstream: &mut Upstream) -> Vec<RemoteToolResponse> {
    let mut responses = Vec::new();
    loop {
        let text = tokio::time::timeout(Duration::from_secs(30), upstream.connection_rx.recv())
            .await
            .expect("the read is answered")
            .expect("the connection is open");
        let response: RemoteToolResponse = parse(&text).get_data().unwrap();
        let done = match &response {
            RemoteToolResponse::Chunk(chunk) => chunk.last,
            RemoteToolResponse::Error(_) => true,
        };
        responses.push(response);
        if done {
            return responses;
        }
    }
}

/// The id the worker received a read under.
fn dispatched_read(worker_rx: &mut mpsc::UnboundedReceiver<ServiceToWorker>) -> String {
    match worker_rx.try_recv() {
        Ok(ServiceToWorker::InvokeRemoteRead(payload)) => payload.request_id,
        other => panic!("read expected, got {other:?}"),
    }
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
        let dispatch_id = dispatched_read(&mut worker_rx);
        assert_ne!(dispatch_id, request_id, "dispatched under its own id");

        relay_remote_read_completed(
            &base,
            RemoteReadCompletedPayload {
                request_id: dispatch_id,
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
    let dispatch_id = dispatched_read(&mut worker_rx);
    drop(upstreams.remove(1));

    relay_remote_read_completed(
        &base,
        RemoteReadCompletedPayload {
            request_id: dispatch_id,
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
    in_process_reads(&mut base, None);
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    for requester in 0..upstreams.len() {
        let request_id = uuid::Uuid::new_v4().to_string();
        handle_inbound_signaling_text(
            remote_read_frame(&request_id),
            &upstreams[requester].ctx,
            false,
        )
        .await;
        let responses = await_read_responses(&mut upstreams[requester]).await;
        assert!(
            responses
                .iter()
                .all(|response| response.request_id() == request_id)
        );
        assert!(
            matches!(responses.last(), Some(RemoteToolResponse::Chunk(c)) if c.last),
            "{responses:?}"
        );
        for (index, upstream) in upstreams.iter_mut().enumerate() {
            assert!(
                upstream.written().is_empty(),
                "upstream {index} received a read for {requester}"
            );
        }
    }
}

/// Default / DeskServer: a read that blocks on the device does not hold up the
/// connection it arrived on. The handler returns at once, so the connection
/// loop keeps taking frames and writing replies; later requests on the same
/// connection are handled, and each read answers only its requester when it
/// finishes.
#[tokio::test]
async fn a_blocked_in_process_read_does_not_hold_up_its_connection() {
    let (mut base, outbound_tx, mut worker_rx, audience) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    in_process_reads(&mut base, Some(hold.clone()));
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    // The local signaling link of Default, then a remote link of DeskServer.
    for requester in [0, 1] {
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        for request_id in [&first, &second] {
            tokio::time::timeout(
                Duration::from_secs(5),
                handle_inbound_signaling_text(
                    remote_read_frame(request_id),
                    &upstreams[requester].ctx,
                    false,
                ),
            )
            .await
            .expect("a blocked read must not hold up the connection loop");
        }
        // Other work on the same connection is still answered meanwhile.
        let recovery = uuid::Uuid::new_v4().to_string();
        let delivered =
            ask_recovery(&upstreams[requester], &mut worker_rx, &recovery, &audience).await;
        relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, "other-work"));
        let written = upstreams[requester].written();
        assert_eq!(written.len(), 1);
        assert_eq!(parse(&written[0]).request_id, recovery);
        assert!(written[0].contains("other-work"));

        hold.add_permits(2);
        let mut answered = Vec::new();
        for _ in 0..2 {
            let responses = await_read_responses(&mut upstreams[requester]).await;
            let id = responses[0].request_id().to_string();
            assert!(responses.iter().all(|response| response.request_id() == id));
            answered.push(id);
        }
        answered.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(answered, expected);
        for (index, upstream) in upstreams.iter_mut().enumerate() {
            assert!(upstream.written().is_empty(), "upstream {index}");
        }
    }
}

/// A blocked in-process read whose connection ends before it finishes is
/// dropped; no other upstream receives it.
#[tokio::test]
async fn a_blocked_in_process_read_for_an_ended_connection_is_dropped() {
    let (mut base, outbound_tx, _worker_rx, _) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let invoker = in_process_reads(&mut base, Some(hold.clone()));
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    tokio::time::timeout(
        Duration::from_secs(5),
        handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[0].ctx, false),
    )
    .await
    .expect("a blocked read must not hold up the connection loop");
    drop(upstreams.remove(0));
    hold.add_permits(1);
    reads_finished(&invoker).await;
    for upstream in &mut upstreams {
        assert!(upstream.written().is_empty());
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

/// A read result larger than one chunk arrives at the requester whole and in
/// order, ending with the one `last` chunk; no other upstream sees any of it.
#[tokio::test]
async fn a_multi_chunk_read_reaches_the_requester_whole_and_in_order() {
    use base64::Engine as _;
    let (mut base, outbound_tx, mut worker_rx, _) = host().await;
    base.remote_read = Some(signaling_router::RemoteReadExecutor::SessionWorker);
    base.settings.write().await.ai_agent.enabled = true;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[0].ctx, false).await;
    let dispatch_id = dispatched_read(&mut worker_rx);
    let limit = desk_agent_protocol::remote_tool::REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT;
    let output: Vec<u8> = (0..limit * 2 + 17).map(|i| (i % 251) as u8).collect();

    relay_remote_read_completed(
        &base,
        RemoteReadCompletedPayload {
            request_id: dispatch_id,
            result: desk_ipc_protocol::message::RemoteReadResult::Output(output.clone()),
        },
    );

    let responses = read_responses(&upstreams[0].written());
    assert_eq!(responses.len(), 3);
    let mut reassembled = Vec::new();
    for (seq, response) in responses.iter().enumerate() {
        let RemoteToolResponse::Chunk(chunk) = response else {
            panic!("chunk expected, got {response:?}");
        };
        assert_eq!(chunk.request_id, request_id);
        assert_eq!(chunk.seq as usize, seq);
        assert_eq!(chunk.last, seq == responses.len() - 1);
        assert_eq!(chunk.total_len, output.len() as u64);
        reassembled.extend(
            base64::engine::general_purpose::STANDARD
                .decode(&chunk.payload_b64)
                .unwrap(),
        );
    }
    assert_eq!(reassembled, output);
    assert!(upstreams[1].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}

/// The session worker running a read is replaced before answering: the
/// requester gets a typed read error, nobody else hears.
#[tokio::test]
async fn a_retired_worker_ends_its_unanswered_reads() {
    let (mut base, outbound_tx, _, _) = host().await;
    let (worker_tx, mut worker_rx) = mpsc::unbounded_channel();
    let worker = base.worker_mgr.install_active_for_test(worker_tx).await;
    base.remote_read = Some(signaling_router::RemoteReadExecutor::SessionWorker);
    base.settings.write().await.ai_agent.enabled = true;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[1].ctx, false).await;
    dispatched_read(&mut worker_rx);

    end_for_retired_worker(&base, &retired(worker));
    let responses = read_responses(&upstreams[1].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)]
            if error.request_id == request_id
                && error.error.kind == desk_agent_protocol::AgentErrorKind::SessionUnavailable
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}

/// While remote access is locked a read is refused with a typed read error,
/// only to the asking upstream.
#[tokio::test]
async fn a_locked_host_refuses_a_read_only_to_the_upstream_that_asked() {
    let (base, outbound_tx, mut worker_rx, _) = locked_host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[2].ctx, false).await;
    assert!(worker_rx.try_recv().is_err());
    let responses = read_responses(&upstreams[2].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)]
            if error.request_id == request_id
                && error.error.kind == desk_agent_protocol::AgentErrorKind::PermissionDenied
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[1].written().is_empty());
}

/// Default / DeskServer: only so many device reads run at once. A read beyond
/// that is refused at once with a retryable error, to its requester only, while
/// other requests on the connection are still handled; once the reads end, a
/// new read runs.
#[tokio::test]
async fn in_process_reads_beyond_the_device_limit_are_refused_as_retryable() {
    use crate::agent_adapter::remote_read::MAX_CONCURRENT_EDGE_READS;
    let (mut base, outbound_tx, mut worker_rx, audience) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let invoker = in_process_reads(&mut base, Some(hold.clone()));
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    for _ in 0..MAX_CONCURRENT_EDGE_READS {
        let request_id = uuid::Uuid::new_v4().to_string();
        handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[0].ctx, false)
            .await;
    }
    assert_eq!(invoker.reads_running(), MAX_CONCURRENT_EDGE_READS);

    let refused = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&refused), &upstreams[1].ctx, false).await;
    let responses = read_responses(&upstreams[1].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)]
            if error.request_id == refused
                && error.error.kind == desk_agent_protocol::AgentErrorKind::HostAtCapacity
                && error.error.retryable
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[2].written().is_empty());
    // The refused id is free again, and other work is still answered.
    let recovery = uuid::Uuid::new_v4().to_string();
    let delivered = ask_recovery(&upstreams[1], &mut worker_rx, &recovery, &audience).await;
    relay_file_recovery_managed(&base, recovery_reply(&delivered.request_id, "other-work"));
    assert!(upstreams[1].written()[0].contains("other-work"));

    hold.add_permits(MAX_CONCURRENT_EDGE_READS);
    reads_finished(&invoker).await;
    for _ in 0..MAX_CONCURRENT_EDGE_READS {
        await_read_responses(&mut upstreams[0]).await;
    }
    hold.add_permits(1);
    handle_inbound_signaling_text(remote_read_frame(&refused), &upstreams[1].ctx, false).await;
    let responses = await_read_responses(&mut upstreams[1]).await;
    assert!(
        matches!(responses.last(), Some(RemoteToolResponse::Chunk(c)) if c.last && c.request_id == refused),
        "{responses:?}"
    );
}

/// Default / DeskServer: an in-process read holds its id while it runs. Another
/// upstream reusing it is refused, a repeated frame on the same connection is
/// ignored, and the original read answers once.
#[tokio::test]
async fn an_in_process_read_holds_its_id_until_it_answers() {
    let (mut base, outbound_tx, _worker_rx, _) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    let invoker = in_process_reads(&mut base, Some(hold.clone()));
    let mut upstreams = upstreams(&base, &outbound_tx).await;
    let request_id = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[0].ctx, false).await;

    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[2].ctx, false).await;
    let responses = read_responses(&upstreams[2].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)]
            if error.request_id == request_id
                && error.error.kind == desk_agent_protocol::AgentErrorKind::InvalidInput
    ));
    handle_inbound_signaling_text(remote_read_frame(&request_id), &upstreams[0].ctx, false).await;
    assert!(upstreams[0].written().is_empty());
    assert_eq!(invoker.reads_running(), 1);

    hold.add_permits(1);
    let responses = await_read_responses(&mut upstreams[0]).await;
    assert!(
        responses
            .iter()
            .all(|response| response.request_id() == request_id)
    );
    reads_finished(&invoker).await;
    assert!(
        upstreams
            .iter_mut()
            .all(|upstream| upstream.written().is_empty())
    );
}

fn terminated_frame(frame: String, connection_id: &str) -> String {
    let mut model: serde_json::Value = serde_json::from_str(&frame).unwrap();
    model["from_connection_id"] = serde_json::Value::String(connection_id.to_string());
    model.to_string()
}

/// A recovery or read request naming a browser connection the host terminated
/// is refused with its typed failure, to the asking upstream only.
#[tokio::test]
async fn a_request_from_a_terminated_connection_is_refused_only_to_its_upstream() {
    let (mut base, outbound_tx, mut worker_rx, audience) = host().await;
    base.settings.write().await.ai_agent.enabled = true;
    in_process_reads(&mut base, None);
    base.pc_registry
        .tombstone_connection("terminated-browser")
        .await;
    let mut upstreams = upstreams(&base, &outbound_tx).await;

    let recovery = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(
        terminated_frame(
            manage_recovery(&recovery, &audience, &[MANAGEMENT_GRANT]),
            "terminated-browser",
        ),
        &upstreams[1].ctx,
        false,
    )
    .await;
    assert!(worker_rx.try_recv().is_err());
    let written = upstreams[1].written();
    assert_eq!(written.len(), 1);
    let reply = parse(&written[0]);
    assert_eq!(reply.request_id, recovery);
    let reply: FileRecoveryReply = reply.get_data().unwrap();
    assert!(matches!(
        reply.outcome,
        FileRecoveryOutcome::Unavailable {
            reason: FileRecoveryFailure::Unauthorized
        }
    ));

    let read = uuid::Uuid::new_v4().to_string();
    handle_inbound_signaling_text(
        terminated_frame(remote_read_frame(&read), "terminated-browser"),
        &upstreams[1].ctx,
        false,
    )
    .await;
    let responses = read_responses(&upstreams[1].written());
    assert!(matches!(
        responses.as_slice(),
        [RemoteToolResponse::Error(error)]
            if error.request_id == read
                && error.error.kind == desk_agent_protocol::AgentErrorKind::PermissionDenied
    ));
    assert!(upstreams[0].written().is_empty());
    assert!(upstreams[2].written().is_empty());
}
