use super::*;

/// The owner-plane host-management frames the central refuses to forward
/// from a capability-scoped code-session (`device_user`). Session-scoped media
/// tuning (`ApplyRemoteSessionSettings` / `UpdateAdaptiveVideoQuality`) and the
/// session/capability frames must NOT be
/// classified owner-plane, or a legitimate support session would break.
#[test]
fn owner_plane_frames_are_classified_for_code_session_denial() {
    use SignalingType::*;
    for t in [GetSystemInfo, ChangeDisplaySettings] {
        assert!(
            is_owner_plane_management_frame(t),
            "{t:?} must be owner-plane (denied for a code-session)"
        );
    }
    for t in [
        RequestRemoteAccess,
        Offer,
        Answer,
        RequireControl,
        ReleaseControl,
        CloseRemoteSession,
        StartTerminal,
        ListTerminalCommands,
        ListFiles,
        DeleteFile,
        CreateDirectory,
        SetPrivateScreenVisibility,
        ApplyRemoteSessionSettings,
        UpdateAdaptiveVideoQuality,
        RetryMediaPipeline,
    ] {
        assert!(
            !is_owner_plane_management_frame(t),
            "{t:?} must NOT be owner-plane (a code-session legitimately uses it)"
        );
    }
}

#[test]
fn media_pipeline_signaling_discriminants_are_stable() {
    assert_eq!(SignalingType::MediaPipelineStateChanged as i32, 217);
    assert_eq!(SignalingType::RetryMediaPipeline as i32, 218);
    assert_eq!(
        serde_json::to_string(&SignalingType::MediaPipelineStateChanged).unwrap(),
        "217"
    );
    assert!(matches!(
        serde_json::from_str::<SignalingType>("218").unwrap(),
        SignalingType::RetryMediaPipeline
    ));
}

/// `ConnectionRemoved` is the wire-level marker the daemon's
/// signaling router keys off to release per-`connection_id`
/// resources. The integer discriminant must stay stable across
/// releases — bumping it would silently desync browsers /
/// daemons running mismatched builds, and the active cleanup
/// path the daemon depends on would just drop on the floor at
/// `SignalingType::Unknown`. Pin both the discriminant and the
/// JSON wire form.
#[test]
fn signaling_type_connection_removed_wire_format_is_stable() {
    // Discriminant: integer 23 is what the JSON deserializer reads.
    // Hard-coded both sides so a `repr(i32)` reorder breaks the test
    // instead of silently shifting the enum's wire value.
    assert_eq!(SignalingType::ConnectionRemoved as i32, 23);

    let json = serde_json::to_string(&SignalingType::ConnectionRemoved)
        .expect("serialize ConnectionRemoved");
    assert_eq!(json, "23");

    let parsed: SignalingType =
        serde_json::from_str("23").expect("deserialize 23 -> ConnectionRemoved");
    assert!(matches!(parsed, SignalingType::ConnectionRemoved));
}

/// The terminal command-completion discriminants must stay stable: a browser
/// and a manager / host on mismatched builds would otherwise desync, with the
/// frame silently collapsing to `SignalingType::Unknown`. The ask (620) routes
/// through the AI authorizer branch and the result (621) through the plain
/// host → control relay branch, exactly like the agent ask/event pair.
#[test]
fn terminal_complete_signaling_discriminants_are_stable() {
    assert_eq!(SignalingType::GenerateTerminalCompletions as i32, 620);
    assert_eq!(SignalingType::TerminalCompletionsGenerated as i32, 621);
    assert_eq!(
        serde_json::to_string(&SignalingType::GenerateTerminalCompletions).unwrap(),
        "620"
    );
    let parsed: SignalingType = serde_json::from_str("621").unwrap();
    assert!(matches!(
        parsed,
        SignalingType::TerminalCompletionsGenerated
    ));
}

#[test]
fn computer_use_signaling_discriminants_are_stable_and_distinct() {
    use SignalingType::*;
    let cases = [
        (DispatchComputerAction, 626),
        (CancelComputerAction, 627),
        (QueryComputerActionState, 628),
        (ComputerActionStarted, 629),
        (ComputerActionCompleted, 630),
        (ComputerActionStateReported, 631),
        (ComputerUseReadinessUpdated, 632),
        (ManageFileRecovery, 647),
        (FileRecoveryManaged, 648),
        (PrepareInputSnapshot, 656),
        (InputSnapshotPrepared, 657),
        (SealInputSnapshot, 658),
        (InputSnapshotSealed, 659),
        (QueryInputSnapshot, 660),
        (InputSnapshotQueried, 661),
        (QueryComputerActionTurn, 651),
        (ComputerActionTurnStatus, 652),
        (StageComputerActionPayload, 653),
        (ComputerActionPayloadStaged, 654),
    ];
    for (signaling_type, tag) in cases {
        assert_eq!(signaling_type as i32, tag);
        assert_eq!(
            serde_json::to_string(&signaling_type).unwrap(),
            tag.to_string()
        );
        assert_eq!(
            serde_json::from_str::<SignalingType>(&tag.to_string()).unwrap(),
            signaling_type
        );
    }
}

/// Empty map (no `Server`-type peers around) must skip the
/// broadcast cleanly. This covers the early-exit path that keeps
/// the helper safe to call from a `Drop` background task — even
/// when the connection map has already been drained.
#[tokio::test]
async fn broadcast_connection_removed_to_servers_no_op_on_empty_map() {
    let empty = SharedConnectionMap::new();
    // Should return without blocking on anything; the assertion is
    // simply that the future completes promptly under the test
    // runtime's default no-IO budget.
    broadcast_connection_removed_to_servers("conn-bye", &empty).await;
    assert_eq!(empty.read().await.len(), 0);
}

/// A target connection absent from this instance's map yields `Ok(false)`
/// (a local miss), the signal `forward_to_peer` uses to fall back to the
/// cross-instance relay.
#[tokio::test]
async fn deliver_to_local_peer_reports_miss_when_absent() {
    let empty = SharedConnectionMap::new();
    let model = SignalingModel::new(
        "req-1",
        SignalingType::Offer,
        Some("from".to_string()),
        Some("missing".to_string()),
        None,
        None,
    );
    let delivered = deliver_to_local_peer(&empty, "from", "missing", &model)
        .await
        .expect("miss path is not an error");
    assert!(!delivered);
}

/// Records the outcome a mock relay should return, so the seam decision can be
/// exercised without a live WS `Session`.
struct MockRelay {
    outcome: RelayOutcome,
    called: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PeerFrameRelay for MockRelay {
    fn relay<'a>(
        &'a self,
        _to: &'a str,
        _from: &'a str,
        _model: &'a SignalingModel,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RelayOutcome, DeskSignalFacadeError>> + 'a>,
    > {
        self.called.store(true, std::sync::atomic::Ordering::SeqCst);
        let outcome = self.outcome;
        Box::pin(async move { Ok(outcome) })
    }
}

fn dummy_model() -> SignalingModel {
    SignalingModel::new(
        "req-1",
        SignalingType::Answer,
        Some("from".to_string()),
        Some("to".to_string()),
        None,
        None,
    )
}

fn is_session_not_found(err: &DeskSignalFacadeError) -> bool {
    matches!(
        err,
        DeskSignalFacadeError::CustomError(e) if e.error_code == DeskErrorCode::SESSION_NOT_FOUND
    )
}

/// No relay (the signal server) + a local miss is a genuine SESSION_NOT_FOUND.
#[tokio::test]
async fn relay_or_not_found_without_relay_is_session_not_found() {
    let model = dummy_model();
    let err = relay_or_not_found(&None, "to", "from", &model, false)
        .await
        .expect_err("a local miss with no relay must error");
    assert!(is_session_not_found(&err));
}

/// No relay + `ignore_connection_not_found` swallows the miss (best-effort
/// frames like terminal replies).
#[tokio::test]
async fn relay_or_not_found_without_relay_honors_ignore_flag() {
    let model = dummy_model();
    relay_or_not_found(&None, "to", "from", &model, true)
        .await
        .expect("ignore flag turns a miss into Ok");
}

/// A relay that delivers the frame resolves the forward successfully.
#[tokio::test]
async fn relay_or_not_found_delivered_is_ok() {
    let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay: Option<Arc<dyn PeerFrameRelay>> = Some(Arc::new(MockRelay {
        outcome: RelayOutcome::Delivered,
        called: called.clone(),
    }));
    let model = dummy_model();
    assert!(
        relay_or_not_found(&relay, "to", "from", &model, false)
            .await
            .expect("a delivered relay resolves Ok")
    );
    assert!(called.load(std::sync::atomic::Ordering::SeqCst));
}

/// A relay that reports the target held by no instance still surfaces
/// SESSION_NOT_FOUND (when not ignoring), and honors the ignore flag otherwise.
#[tokio::test]
async fn relay_or_not_found_not_found_falls_through() {
    let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay: Option<Arc<dyn PeerFrameRelay>> = Some(Arc::new(MockRelay {
        outcome: RelayOutcome::NotFound,
        called: called.clone(),
    }));
    let model = dummy_model();
    let err = relay_or_not_found(&relay, "to", "from", &model, false)
        .await
        .expect_err("relay NotFound with no ignore must error");
    assert!(is_session_not_found(&err));
    assert!(called.load(std::sync::atomic::Ordering::SeqCst));

    assert!(
        !relay_or_not_found(&relay, "to", "from", &model, true)
            .await
            .expect("relay NotFound with ignore is Ok")
    );
}

/// Build a frame with the given target and response/request nature.
fn frame(to: Option<&str>, is_response: bool) -> SignalingModel {
    SignalingModel::new(
        "req-1",
        if is_response {
            SignalingType::TerminalCommandsListed
        } else {
            SignalingType::ListTerminalCommands
        },
        None,
        to.map(str::to_string),
        None,
        is_response.then(crate::model::signal::SignalingResponseState::success),
    )
}

/// A body-less response with no `to_connection_id` (e.g. a `ListTerminalCommands`
/// response the daemon broadcast to a non-owning upstream) is dropped, not
/// surfaced as "To connection id can't be none".
#[test]
fn classify_orphaned_response_without_target_is_dropped() {
    let model = frame(None, true);
    assert!(matches!(
        classify_unmatched_forward(&model, false),
        UnmatchedForward::Drop
    ));
}

/// A *request* with no target is still a protocol error (a client must address
/// its request), regardless of the ignore flag.
#[test]
fn classify_request_without_target_is_missing_target() {
    let model = frame(None, false);
    assert!(matches!(
        classify_unmatched_forward(&model, true),
        UnmatchedForward::MissingTarget
    ));
}

/// A response addressed to a connection this central does not hold (e.g. a
/// `TerminalStarted` broadcast to a non-owning upstream) is delivered
/// best-effort: a local + relay miss must be ignored, never SESSION_NOT_FOUND.
#[test]
fn classify_response_with_target_ignores_miss() {
    let model = frame(Some("peer"), true);
    match classify_unmatched_forward(&model, false) {
        UnmatchedForward::Deliver {
            to,
            ignore_not_found,
        } => {
            assert_eq!(to, "peer");
            assert!(ignore_not_found, "a response miss must be benign");
        }
        other => panic!(
            "expected Deliver, got a different variant: {}",
            match other {
                UnmatchedForward::Drop => "Drop",
                UnmatchedForward::MissingTarget => "MissingTarget",
                UnmatchedForward::Deliver { .. } => unreachable!(),
            }
        ),
    }
}

/// A *request* addressed to an absent connection keeps strict semantics: with
/// no ignore flag a miss surfaces SESSION_NOT_FOUND so a control end learns the
/// peer is offline.
#[test]
fn classify_request_with_target_is_strict_by_default() {
    let model = frame(Some("peer"), false);
    match classify_unmatched_forward(&model, false) {
        UnmatchedForward::Deliver {
            to,
            ignore_not_found,
        } => {
            assert_eq!(to, "peer");
            assert!(!ignore_not_found, "a request miss must stay strict");
        }
        _ => panic!("expected Deliver"),
    }
}

/// The explicit ignore flag still wins for a request (best-effort terminal
/// replies pass it), so a miss is swallowed.
#[test]
fn classify_request_with_target_honors_explicit_ignore() {
    let model = frame(Some("peer"), false);
    match classify_unmatched_forward(&model, true) {
        UnmatchedForward::Deliver {
            ignore_not_found, ..
        } => assert!(ignore_not_found),
        _ => panic!("expected Deliver"),
    }
}

#[actix_web::test]
async fn browser_cannot_spoof_response_state_or_code_session_responses() {
    use crate::model::auth_context::AuthContext;
    use crate::model::peer::{PeerInfo, SignalingPeer};
    use crate::model::signal::{SignalingResponseState, SignalingUser};
    use actix_web::{FromRequest, test::TestRequest, web};

    struct TestUser;
    impl SignalingUser for TestUser {
        fn get_access(&self) -> Option<&str> {
            None
        }
        fn get_target_connection_id(&self) -> Option<&str> {
            None
        }
    }

    async fn make_handler(
        auth: AuthContext,
    ) -> (actix_web::body::BoxBody, SignalingHandler<TestUser>) {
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
        let remote_desk_type = auth.remote_desk_type;
        let handler = SignalingHandler::init(
            "conn-1".into(),
            SignalingPeer {
                version_info: None,
                peer: PeerInfo {
                    remote_desk_type,
                    operation_system: Default::default(),
                    display_name: None,
                },
                server: None,
            },
            web::Data::new(SharedConnectionMap::new()),
            session,
            TestUser,
            None,
            None,
            None,
            auth,
            CredentialPolicy::Plain,
            1,
            None,
        )
        .await
        .unwrap();
        (response.into_body(), handler)
    }

    async fn read_ws_text_frame(body: &mut actix_web::body::BoxBody) -> SignalingModel {
        use actix_web::body::MessageBody;
        use std::pin::Pin;
        let bytes = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            futures::future::poll_fn(|cx| Pin::new(&mut *body).poll_next(cx)),
        )
        .await
        .expect("expected WS frame")
        .expect("stream open")
        .expect("valid bytes");
        let offset = match bytes[1] & 0x7f {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        serde_json::from_slice(&bytes[offset..]).unwrap()
    }

    let ok_state = Some(SignalingResponseState::success());
    for auth in [
        AuthContext::cookie(1, RemoteDeskTypeEnum::Browser),
        AuthContext::code_session("code-1"),
    ] {
        let (mut body, mut handler) = make_handler(auth).await;
        // Spoofed response_state on request frames is refused with a registered error response.
        let mut req_frame = SignalingModel::new(
            "r1-req",
            SignalingType::RequestRemoteAccess,
            Some("conn-1".into()),
            Some("peer".into()),
            None,
            None,
        );
        req_frame.response_state = ok_state.clone();
        let control = handler
            .handle_message(serde_json::to_string(&req_frame).unwrap().into())
            .await
            .expect("refuse_inbound answers request instead of dropping silently");
        assert!(matches!(control, MessageControl::Continue));
        let reply = read_ws_text_frame(&mut body).await;
        assert_eq!(reply.signaling_type, SignalingType::RemoteAccessInitialized);
        assert_eq!(reply.request_id, "r1-req");
        assert_eq!(
            reply.response_state.as_ref().map(|s| s.error_code),
            Some(DeskErrorCode::PERMISSION_ERROR.code())
        );

        // Non-request frames carrying spoofed response_state are refused/dropped cleanly.
        for ty in [SignalingType::Offer, SignalingType::SendTerminalInput] {
            let mut m = SignalingModel::new(
                "r1",
                ty,
                Some("conn-1".into()),
                Some("peer".into()),
                None,
                None,
            );
            m.response_state = ok_state.clone();
            let control = handler
                .handle_message(serde_json::to_string(&m).unwrap().into())
                .await
                .expect("refuse_inbound drops non-request frame");
            assert!(matches!(control, MessageControl::Continue));
        }
        // Response-only signaling types from either CookieAuth or CodeSession browser must be rejected.
        let resp = SignalingModel::new(
            "r2",
            SignalingType::ControlAccepted,
            Some("conn-1".into()),
            Some("peer".into()),
            None,
            None,
        );
        let err = handler
            .handle_message(serde_json::to_string(&resp).unwrap().into())
            .await
            .expect_err("browser originating response type must fail");
        assert!(
            matches!(err, DeskSignalFacadeError::CustomError(e) if e.error_code == DeskErrorCode::PERMISSION_ERROR)
        );
    }

    // Legitimate server Answer carrying response_state is NOT blocked by the browser guard.
    let (_server_body, mut server) =
        make_handler(AuthContext::token_auth(1, 1, RemoteDeskTypeEnum::Server)).await;
    let mut answer = SignalingModel::new(
        "r3",
        SignalingType::Answer,
        Some("conn-1".into()),
        Some("missing-peer".into()),
        None,
        None,
    );
    answer.response_state = ok_state.clone();
    // WebRTC frames are no longer misclassified as responses via `response_state`,
    // so forwarding to a missing peer returns SESSION_NOT_FOUND rather than PERMISSION_ERROR.
    let err = server
        .handle_message(serde_json::to_string(&answer).unwrap().into())
        .await
        .expect_err("missing peer for WebRtc Answer surfaces SESSION_NOT_FOUND");
    assert!(
        matches!(err, DeskSignalFacadeError::CustomError(e) if e.error_code == DeskErrorCode::SESSION_NOT_FOUND)
    );

    // An actual Response-role frame to a missing peer passes the guard and is benignly ignored.
    let mut resp = SignalingModel::new(
        "r4",
        SignalingType::TerminalCommandsListed,
        Some("conn-1".into()),
        Some("missing-peer".into()),
        None,
        None,
    );
    resp.response_state = ok_state;
    server
        .handle_message(serde_json::to_string(&resp).unwrap().into())
        .await
        .expect("server Response with response_state must pass guard and drop miss");
}

#[test]
fn classify_unmatched_forward_ignores_spoofed_response_state_on_requests() {
    let mut request = SignalingModel::new(
        "req-spoof",
        SignalingType::RequestRemoteAccess,
        Some("browser-1".into()),
        None,
        None,
        None,
    );
    request.response_state = Some(crate::model::signal::SignalingResponseState::success());
    assert!(matches!(
        classify_unmatched_forward(&request, false),
        UnmatchedForward::MissingTarget
    ));

    let response = SignalingModel::new(
        "resp-1",
        SignalingType::ControlAccepted,
        Some("host-1".into()),
        None,
        None,
        None,
    );
    assert!(matches!(
        classify_unmatched_forward(&response, false),
        UnmatchedForward::Drop
    ));
}
