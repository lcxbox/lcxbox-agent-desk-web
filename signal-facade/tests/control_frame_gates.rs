//! Inbound gates of the shared signaling handler: the dedicated terminal socket
//! whitelist, the control-authorizer lock ownership and reject replies.

use actix_web::{FromRequest, HttpResponse, body::MessageBody, test::TestRequest, web};
use desk_signal_facade::{
    model::{
        auth_context::AuthContext,
        connection::{ConnectionState, SharedConnectionMap},
        peer::{PeerInfo, SignalingPeer},
        signal::{
            RemoteDeskTypeEnum, SignalingModel, SignalingResponseState, SignalingType,
            SignalingUser,
        },
        version::VersionInfo,
    },
    service::{
        ControlFrameAuthorizer, ControlFrameOutcome, CredentialPolicy,
        RemoteAccessAdmissionAuthorizer, RemoteAccessAdmissionOutcome, SignalingHandler,
        admit_remote_access, is_control_authorizer_frame,
    },
};
use desk_utils::error::DeskErrorCode;
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
};
use strum::IntoEnumIterator;

struct Owner;
impl SignalingUser for Owner {
    fn get_access(&self) -> Option<&str> {
        None
    }
    fn get_target_connection_id(&self) -> Option<&str> {
        None
    }
}

async fn websocket() -> (HttpResponse, actix_ws::Session) {
    let req = TestRequest::get()
        .insert_header(("upgrade", "websocket"))
        .insert_header(("connection", "upgrade"))
        .insert_header(("sec-websocket-version", "13"))
        .insert_header(("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="))
        .to_http_request();
    let payload = web::Payload::from_request(&req, &mut actix_web::dev::Payload::None)
        .await
        .unwrap();
    let (response, session, _) = actix_ws::handle(&req, payload).unwrap();
    (response, session)
}

/// The next text frame written to a socket, or `None` when nothing arrives.
async fn next_frame(body: &mut actix_web::body::BoxBody) -> Option<SignalingModel> {
    let bytes = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        futures_util::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)),
    )
    .await
    .ok()??
    .ok()?;
    assert_eq!(bytes[0] & 0xf, 1);
    let offset = match bytes[1] & 0x7f {
        126 => 4,
        127 => 10,
        _ => 2,
    };
    Some(serde_json::from_slice(&bytes[offset..]).unwrap())
}

async fn handler(
    id: &str,
    map: web::Data<SharedConnectionMap>,
    remote_desk_type: RemoteDeskTypeEnum,
    auth_context: AuthContext,
) -> (actix_web::body::BoxBody, SignalingHandler<Owner>) {
    let (response, session) = websocket().await;
    let peer = SignalingPeer {
        version_info: Some(VersionInfo {
            api_version: 1,
            build_number: 0,
            commit_hash: String::new(),
            debug_build: cfg!(debug_assertions),
        }),
        peer: PeerInfo {
            remote_desk_type,
            operation_system: Default::default(),
            display_name: None,
        },
        server: None,
    };
    let handler = SignalingHandler::init(
        id.into(),
        peer,
        map,
        session,
        Owner,
        None,
        None,
        None,
        auth_context,
        CredentialPolicy::Plain,
        1,
        None,
    )
    .await
    .unwrap();
    (response.into_body(), handler)
}

async fn browser(
    id: &str,
    map: web::Data<SharedConnectionMap>,
) -> (actix_web::body::BoxBody, SignalingHandler<Owner>) {
    handler(
        id,
        map,
        RemoteDeskTypeEnum::Browser,
        AuthContext::cookie(1, RemoteDeskTypeEnum::Browser),
    )
    .await
}

async fn host(
    id: &str,
    map: web::Data<SharedConnectionMap>,
) -> (actix_web::body::BoxBody, SignalingHandler<Owner>) {
    handler(
        id,
        map,
        RemoteDeskTypeEnum::Server,
        AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
    )
    .await
}

fn frame(signaling_type: SignalingType, request_id: &str, to: Option<&str>) -> SignalingModel {
    SignalingModel::new(
        request_id,
        signaling_type,
        None,
        to.map(str::to_string),
        Some(serde_json::json!({})),
        None,
    )
}

async fn send(
    handler: &mut SignalingHandler<Owner>,
    model: &SignalingModel,
) -> Result<(), DeskErrorCode> {
    handler
        .handle_message(serde_json::to_string(model).unwrap().into())
        .await
        .map(|_| ())
        .map_err(|error| match error {
            desk_signal_facade::error::DeskSignalFacadeError::CustomError(error) => {
                error.error_code
            }
            _ => DeskErrorCode::SYSTEM_ERROR,
        })
}

/// Records every frame type it sees and answers with a fixed outcome.
struct RecordingAuthorizer {
    seen: Mutex<Vec<(SignalingType, bool)>>,
    reject: Option<DeskErrorCode>,
}

impl RecordingAuthorizer {
    fn new(reject: Option<DeskErrorCode>) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            reject,
        })
    }
    fn seen(&self) -> Vec<(SignalingType, bool)> {
        self.seen.lock().unwrap().clone()
    }
}

impl ControlFrameAuthorizer for RecordingAuthorizer {
    fn authorize<'a>(
        &'a self,
        _actor: &'a ConnectionState,
        _connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
        remote_access: Option<&'a dyn RemoteAccessAdmissionAuthorizer>,
    ) -> Pin<Box<dyn Future<Output = ControlFrameOutcome> + Send + 'a>> {
        Box::pin(async move {
            self.seen
                .lock()
                .unwrap()
                .push((model.signaling_type, remote_access.is_some()));
            match self.reject {
                Some(code) => ControlFrameOutcome::Reject {
                    code,
                    message: "not permitted by policy".into(),
                },
                None => ControlFrameOutcome::Handled,
            }
        })
    }
}

/// A lock admission that rejects everything and counts its calls.
#[derive(Default)]
struct Locked {
    calls: Mutex<Vec<SignalingType>>,
}

impl RemoteAccessAdmissionAuthorizer for Locked {
    fn authorize<'a>(
        &'a self,
        _source: &'a ConnectionState,
        _connections: &'a SharedConnectionMap,
        model: &'a SignalingModel,
    ) -> Pin<Box<dyn Future<Output = RemoteAccessAdmissionOutcome> + Send + 'a>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(model.signaling_type);
            RemoteAccessAdmissionOutcome::Reject {
                code: DeskErrorCode::REMOTE_ACCESS_LOCKED,
                message: "Remote access is locked by the host".into(),
            }
        })
    }
}

fn error_code(model: &SignalingModel) -> i32 {
    model.response_state.as_ref().unwrap().error_code
}

#[actix_web::test]
async fn terminal_socket_accepts_only_heartbeat_and_input_for_its_handshake_target() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (mut target_body, _target) = host("host-a", map.clone()).await;
    let (mut other_body, _other) = host("host-b", map.clone()).await;
    let (mut terminal_body, terminal) = browser("terminal", map.clone()).await;
    let authorizer = RecordingAuthorizer::new(None);
    let mut terminal = terminal
        .with_control_authorizer(authorizer.clone())
        .with_terminal_target("host-a".into());
    terminal
        .connection_state
        .terminal_connection_ids
        .write()
        .await
        .insert("terminal".into());

    // A local heartbeat is answered on the terminal socket.
    let heartbeat = frame(SignalingType::SendHeartbeat, "heartbeat", None);
    send(&mut terminal, &heartbeat).await.unwrap();
    let ack = next_frame(&mut terminal_body).await.unwrap();
    assert_eq!(ack.signaling_type, SignalingType::HeartbeatAcknowledged);
    assert_eq!(ack.request_id, "heartbeat");
    assert_eq!(error_code(&ack), 0);

    // Input and resize for the handshake target are relayed to it.
    for signaling_type in [
        SignalingType::SendTerminalInput,
        SignalingType::ResizeTerminal,
    ] {
        send(
            &mut terminal,
            &frame(signaling_type, "input", Some("host-a")),
        )
        .await
        .unwrap();
        let relayed = next_frame(&mut target_body).await.unwrap();
        assert_eq!(relayed.signaling_type, signaling_type);
        assert_eq!(relayed.from_connection_id.as_deref(), Some("terminal"));
    }

    // Input for any other device is refused and never relayed.
    send(
        &mut terminal,
        &frame(SignalingType::SendTerminalInput, "stray", Some("host-b")),
    )
    .await
    .unwrap();
    assert!(next_frame(&mut other_body).await.is_none());
    assert!(next_frame(&mut terminal_body).await.is_none());

    // A heartbeat addressed to a device is not a local heartbeat.
    send(
        &mut terminal,
        &frame(SignalingType::SendHeartbeat, "addressed", Some("host-a")),
    )
    .await
    .unwrap();
    let refused = next_frame(&mut terminal_body).await.unwrap();
    assert_eq!(refused.signaling_type, SignalingType::HeartbeatAcknowledged);
    assert_eq!(error_code(&refused), DeskErrorCode::PERMISSION_ERROR.code());
    assert!(next_frame(&mut target_body).await.is_none());

    // Every AI frame is refused on the terminal socket, even for the handshake
    // target: requests get their declared response with the original request id,
    // and nothing reaches the device or the control authorizer.
    for signaling_type in SignalingType::iter().filter(|t| is_control_authorizer_frame(*t)) {
        let ai = frame(signaling_type, "ai-request", Some("host-a"));
        send(&mut terminal, &ai).await.unwrap();
        match desk_signal_facade::service::response_type_for_request(signaling_type) {
            Some(response_type) => {
                let reply = next_frame(&mut terminal_body).await.unwrap();
                assert_eq!(reply.signaling_type, response_type, "{signaling_type:?}");
                assert_eq!(reply.request_id, "ai-request");
                assert_eq!(error_code(&reply), DeskErrorCode::PERMISSION_ERROR.code());
            }
            None => assert!(next_frame(&mut terminal_body).await.is_none()),
        }
        assert!(
            next_frame(&mut target_body).await.is_none(),
            "{signaling_type:?} reached the device"
        );
    }
    assert!(authorizer.seen().is_empty());

    // Remote-desktop frames are refused on the terminal socket too.
    send(
        &mut terminal,
        &frame(SignalingType::Offer, "offer", Some("host-a")),
    )
    .await
    .unwrap();
    assert!(next_frame(&mut target_body).await.is_none());
}

#[actix_web::test]
async fn authorizer_reject_answers_requests_with_their_registered_response_type() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (mut host_body, _host) = host("host-a", map.clone()).await;
    let (mut browser_body, browser) = browser("browser", map.clone()).await;
    let mut browser = browser.with_control_authorizer(RecordingAuthorizer::new(Some(
        DeskErrorCode::PERMISSION_ERROR,
    )));

    for (request, response) in [
        (
            SignalingType::PreviewExecution,
            SignalingType::ExecutionPreviewGenerated,
        ),
        (
            SignalingType::ResolveExecution,
            SignalingType::ExecutionCompleted,
        ),
        (
            SignalingType::ControlExecution,
            SignalingType::ExecutionStateReported,
        ),
        (
            SignalingType::DispatchComputerAction,
            SignalingType::ComputerActionCompleted,
        ),
        (
            SignalingType::CancelComputerAction,
            SignalingType::ComputerActionStateReported,
        ),
        (
            SignalingType::QueryComputerActionState,
            SignalingType::ComputerActionStateReported,
        ),
        (
            SignalingType::InvokeAgentCapability,
            SignalingType::AgentCapabilityCompleted,
        ),
    ] {
        let request_id = format!("req-{}", request as i32);
        send(&mut browser, &frame(request, &request_id, Some("host-a")))
            .await
            .unwrap();
        let reply = next_frame(&mut browser_body).await.unwrap();
        assert_eq!(reply.signaling_type, response);
        assert_eq!(reply.request_id, request_id);
        assert_eq!(reply.to_connection_id.as_deref(), Some("browser"));
        assert_eq!(reply.from_connection_id.as_deref(), Some("host-a"));
        assert_eq!(error_code(&reply), DeskErrorCode::PERMISSION_ERROR.code());
        assert!(reply.get_raw_data().is_none());
        assert!(next_frame(&mut host_body).await.is_none());
    }

    // A refused command has no response: it is dropped without a reply.
    let command = SignalingType::CancelAiAgent;
    send(&mut browser, &frame(command, "command", Some("host-a")))
        .await
        .unwrap();
    assert!(next_frame(&mut browser_body).await.is_none());
    assert!(next_frame(&mut host_body).await.is_none());
}

#[actix_web::test]
async fn ai_frames_leave_the_lock_to_the_authorizer_and_other_frames_keep_the_pre_check() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (mut host_body, _host) = host("host-a", map.clone()).await;
    let (mut browser_body, browser) = browser("browser", map.clone()).await;
    let authorizer = RecordingAuthorizer::new(None);
    let locked = Arc::new(Locked::default());
    let mut browser = browser
        .with_control_authorizer(authorizer.clone())
        .with_remote_access_admission_authorizer(locked.clone());

    // Every AI frame reaches the authorizer by type, and the handler hands it
    // the lock admission instead of pre-checking the lock itself.
    let ai_types: Vec<_> = SignalingType::iter()
        .filter(|t| is_control_authorizer_frame(*t))
        .collect();
    for signaling_type in &ai_types {
        let ai = frame(*signaling_type, "ai", Some("host-a"));
        send(&mut browser, &ai).await.unwrap();
    }
    assert_eq!(
        authorizer.seen(),
        ai_types.iter().map(|t| (*t, true)).collect::<Vec<_>>()
    );
    assert!(locked.calls.lock().unwrap().is_empty());

    // Browsers cannot attach `response_state` to non-response frames to bypass
    // checks (neither AI control frames nor non-AI frames).
    let mut spoofed_preview = frame(SignalingType::PreviewExecution, "spoof", Some("host-a"));
    spoofed_preview.response_state = Some(SignalingResponseState::success());
    assert_eq!(send(&mut browser, &spoofed_preview).await, Ok(()));
    let reply = next_frame(&mut browser_body)
        .await
        .expect("refuse_inbound answers PreviewExecution");
    assert_eq!(
        reply.signaling_type,
        SignalingType::ExecutionPreviewGenerated
    );
    assert_eq!(reply.request_id, "spoof");
    assert_eq!(
        reply.response_state.as_ref().map(|s| s.error_code),
        Some(DeskErrorCode::PERMISSION_ERROR.code())
    );
    assert!(next_frame(&mut host_body).await.is_none());

    let mut spoofed_offer = frame(SignalingType::Offer, "spoof", Some("host-a"));
    spoofed_offer.response_state = Some(SignalingResponseState::success());
    assert_eq!(send(&mut browser, &spoofed_offer).await, Ok(()));
    assert!(next_frame(&mut browser_body).await.is_none());
    assert!(next_frame(&mut host_body).await.is_none());

    assert_eq!(authorizer.seen().len(), ai_types.len());
    assert!(locked.calls.lock().unwrap().is_empty());

    // Non-AI frames keep the generic lock pre-check exactly as before.
    for signaling_type in [
        SignalingType::Offer,
        SignalingType::UpdateAdaptiveVideoQuality,
    ] {
        assert_eq!(
            send(
                &mut browser,
                &frame(signaling_type, "media", Some("host-a"))
            )
            .await,
            Ok(())
        );
        assert!(next_frame(&mut browser_body).await.is_none());
        assert!(next_frame(&mut host_body).await.is_none());
    }
    assert_eq!(
        *locked.calls.lock().unwrap(),
        vec![
            SignalingType::Offer,
            SignalingType::UpdateAdaptiveVideoQuality
        ]
    );
}

#[actix_web::test]
async fn ai_frames_without_an_authorizer_keep_the_lock_pre_check() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (mut host_body, _host) = host("host-a", map.clone()).await;
    let (mut browser_body, browser) = browser("browser", map.clone()).await;
    let locked = Arc::new(Locked::default());
    let mut browser = browser.with_remote_access_admission_authorizer(locked.clone());
    assert_eq!(
        send(
            &mut browser,
            &frame(SignalingType::PreviewExecution, "preview", Some("host-a"))
        )
        .await,
        Ok(())
    );
    let reply = next_frame(&mut browser_body)
        .await
        .expect("refuse_inbound answers PreviewExecution");
    assert_eq!(
        reply.signaling_type,
        SignalingType::ExecutionPreviewGenerated
    );
    assert_eq!(reply.request_id, "preview");
    assert_eq!(
        reply.response_state.as_ref().map(|s| s.error_code),
        Some(DeskErrorCode::REMOTE_ACCESS_LOCKED.code())
    );
    assert!(next_frame(&mut host_body).await.is_none());
}

#[actix_web::test]
async fn admit_remote_access_runs_the_handler_admission_or_allows_without_one() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (_body, browser) = browser("browser", map.clone()).await;
    let model = frame(
        SignalingType::GenerateTerminalCompletions,
        "ask",
        Some("host-a"),
    );
    assert!(matches!(
        admit_remote_access(None, &browser.connection_state, &map, &model).await,
        RemoteAccessAdmissionOutcome::Allow
    ));
    let locked = Locked::default();
    assert!(matches!(
        admit_remote_access(Some(&locked), &browser.connection_state, &map, &model).await,
        RemoteAccessAdmissionOutcome::Reject { code, .. } if code == DeskErrorCode::REMOTE_ACCESS_LOCKED
    ));
}

#[actix_web::test]
async fn rejecting_new_sessions_refuses_request_remote_access_with_127() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (mut host_body, _host) = host("host-a", map.clone()).await;
    let (mut browser_body, mut browser) = browser("browser", map.clone()).await;

    browser
        .connection_state
        .lifecycle
        .set_rejecting_new_sessions(true);
    let req = SignalingModel::new(
        "req-remote-1",
        SignalingType::RequestRemoteAccess,
        None,
        Some("host-a".into()),
        Some(serde_json::json!({ "purpose": "remote_desktop" })),
        None,
    );
    let text = serde_json::to_string(&req).unwrap();
    let control = browser.handle_message(text.into()).await.unwrap();
    assert_eq!(
        control,
        desk_signal_facade::service::MessageControl::Continue
    );

    let reply = next_frame(&mut browser_body)
        .await
        .expect("refusal reply on browser socket");
    assert_eq!(reply.request_id, "req-remote-1");
    assert_eq!(reply.signaling_type, SignalingType::RemoteAccessInitialized);
    assert_eq!(
        reply.response_state.unwrap().error_code,
        DeskErrorCode::CLIENT_VERSION_REJECTED.code()
    );
    assert!(next_frame(&mut host_body).await.is_none());
}

#[actix_web::test]
async fn heartbeat_version_rejected_returns_127_with_same_request_id_and_closes() {
    struct VersionRejectedAuthorizer;
    #[async_trait::async_trait]
    impl desk_signal_facade::service::CredentialHeartbeatAuthorizer for VersionRejectedAuthorizer {
        async fn authorize_heartbeat(
            &self,
            _state: &ConnectionState,
        ) -> desk_signal_facade::service::CredentialHeartbeatOutcome {
            desk_signal_facade::service::CredentialHeartbeatOutcome::VersionRejected {
                message: "Blocked build".to_string(),
            }
        }
    }

    let map = web::Data::new(SharedConnectionMap::new());
    let (response, session) = websocket().await;
    let mut host_body = response.into_body();
    let peer = SignalingPeer {
        version_info: Some(VersionInfo {
            api_version: 1,
            build_number: 42,
            commit_hash: String::new(),
            debug_build: false,
        }),
        peer: PeerInfo {
            remote_desk_type: RemoteDeskTypeEnum::Server,
            operation_system: Default::default(),
            display_name: None,
        },
        server: None,
    };
    let mut host_handler = SignalingHandler::init(
        "host-version-rejected".into(),
        peer,
        map,
        session,
        Owner,
        None,
        None,
        None,
        AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server),
        CredentialPolicy::ManagerToken(Arc::new(VersionRejectedAuthorizer)),
        1,
        None,
    )
    .await
    .unwrap();

    let hb = SignalingModel::new(
        "hb-req-127",
        SignalingType::SendHeartbeat,
        None,
        None,
        None,
        None,
    );
    let control = host_handler
        .handle_message(serde_json::to_string(&hb).unwrap().into())
        .await
        .unwrap();
    assert_eq!(control, desk_signal_facade::service::MessageControl::Close);

    let reply = next_frame(&mut host_body)
        .await
        .expect("heartbeat error reply");
    assert_eq!(reply.request_id, "hb-req-127");
    assert_eq!(reply.signaling_type, SignalingType::HeartbeatAcknowledged);
    let state = reply.response_state.unwrap();
    assert_eq!(
        state.error_code,
        DeskErrorCode::CLIENT_VERSION_REJECTED.code()
    );
    assert_eq!(state.message.as_deref(), Some("Blocked build"));
}

#[actix_web::test]
async fn with_terminal_target_syncs_lifecycle_target_connection_id() {
    let map = web::Data::new(SharedConnectionMap::new());
    let (_body, browser) = browser("term-browser", map.clone()).await;
    assert_eq!(
        browser
            .connection_state
            .lifecycle
            .terminal_target_connection_id(),
        None
    );

    let browser = browser.with_terminal_target("host-target-9".into());
    assert_eq!(
        browser
            .connection_state
            .lifecycle
            .terminal_target_connection_id()
            .as_deref(),
        Some("host-target-9")
    );
}
