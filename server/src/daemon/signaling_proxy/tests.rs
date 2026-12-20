use super::*;
use crate::daemon::pc_manager::PcRegistry;
use crate::host_control::HostControlHub;
use crate::model::settings::{Settings, SharedSettings};
use desk_signal_facade::model::request_remote_authz::REQUEST_REMOTE_AUTHZ_VERSION;
use desk_signal_facade::model::security_settings::SecuritySettings;
use desk_signal_facade::model::signal::{RequestRemoteModel, SignalingModel, SignalingType};

const RR_AUDIENCE: &str = "host-client-abc";
const RR_NOW: &str = "2026-01-01T00:00:00Z";

#[test]
fn stopping_audio_rejects_late_active_for_the_same_generation() {
    use desk_ipc_protocol::message::AudioPipelinePhase;

    assert!(!audio_phase_is_authorized(
        Some(AudioPipelinePhase::Off),
        false,
        AudioPipelinePhase::Active,
    ));
    assert!(audio_phase_is_authorized(
        Some(AudioPipelinePhase::Off),
        false,
        AudioPipelinePhase::Off,
    ));
    assert!(audio_phase_is_authorized(
        Some(AudioPipelinePhase::Off),
        false,
        AudioPipelinePhase::Failed,
    ));
    assert!(audio_phase_is_authorized(
        Some(AudioPipelinePhase::Active),
        true,
        AudioPipelinePhase::Active,
    ));
    // Once Off has settled, desired=false remains the fence against a still
    // later duplicate Active even though there is no pending terminal.
    assert!(!audio_phase_is_authorized(
        None,
        false,
        AudioPipelinePhase::Active,
    ));
}

#[test]
fn rejected_media_command_wakes_the_matching_terminal_waiter() {
    use crate::daemon::pc_manager::{MediaSlotLifecycle, PerConnectionMediaCoordinator};
    use desk_ipc_protocol::message::{
        MediaKind, MediaSettingsAppliedPayload, MediaSettingsApplyOutcome,
    };

    let mut coordinator = PerConnectionMediaCoordinator {
        current_apply_request_id: Some("settings-1".to_string()),
        ..Default::default()
    };
    coordinator.video.generation = 2;
    coordinator.video.lifecycle = MediaSlotLifecycle::Transitioning;
    coordinator.video.pending_generation = Some(2);
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    coordinator.video_terminal_waiter = Some((2, tx));
    let payload = MediaSettingsAppliedPayload {
        source_request_id: Some("settings-1".to_string()),
        connection_id: "conn-1".to_string(),
        connection_epoch: "epoch-1".to_string(),
        media_kind: MediaKind::Video,
        generation: 2,
        outcome: MediaSettingsApplyOutcome::GenerationMismatch,
        error_code: None,
    };

    assert!(reject_media_settings_command(&mut coordinator, &payload));
    assert_eq!(
        rx.try_recv(),
        Ok(Err(MediaSettingsApplyOutcome::GenerationMismatch))
    );
    assert_eq!(coordinator.video.lifecycle, MediaSlotLifecycle::Stable);
    assert_eq!(coordinator.video.pending_generation, None);
}

#[test]
fn rejected_media_command_ignores_a_stale_request_correlation() {
    use crate::daemon::pc_manager::PerConnectionMediaCoordinator;
    use desk_ipc_protocol::message::{
        MediaKind, MediaSettingsAppliedPayload, MediaSettingsApplyOutcome,
    };

    let mut coordinator = PerConnectionMediaCoordinator {
        current_apply_request_id: Some("settings-2".to_string()),
        ..Default::default()
    };
    coordinator.audio.generation = 3;
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    coordinator.audio_terminal_waiter = Some((3, tx));
    let payload = MediaSettingsAppliedPayload {
        source_request_id: Some("settings-1".to_string()),
        connection_id: "conn-1".to_string(),
        connection_epoch: "epoch-1".to_string(),
        media_kind: MediaKind::Audio,
        generation: 3,
        outcome: MediaSettingsApplyOutcome::Failed,
        error_code: None,
    };

    assert!(!reject_media_settings_command(&mut coordinator, &payload));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[test]
fn manager_heartbeat_probe_only_accepts_the_dedicated_correlated_response() {
    let acknowledged = SignalingModel::success_response::<()>(
        "heartbeat-1",
        SignalingType::HeartbeatAcknowledged,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(is_correlated_heartbeat_ack(&acknowledged, "heartbeat-1"));

    let typed_error = SignalingModel::error(
        "heartbeat-1",
        SignalingType::HeartbeatAcknowledged,
        None,
        None,
        DeskErrorCode::MANAGER_CREDENTIAL_REVOKED,
        "revoked",
    )
    .unwrap();
    assert!(is_correlated_heartbeat_ack(&typed_error, "heartbeat-1"));

    let request_echo = SignalingModel::success_response::<()>(
        "heartbeat-1",
        SignalingType::SendHeartbeat,
        None,
        None,
        None,
    )
    .unwrap();
    assert!(!is_correlated_heartbeat_ack(&request_echo, "heartbeat-1"));
    assert!(!is_correlated_heartbeat_ack(&acknowledged, "heartbeat-2"));
}

/// Read the one lifecycle frame that was emitted.
fn expect_lifecycle(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> ExecLifecyclePayload {
    let text = rx.try_recv().expect("no lifecycle frame was sent");
    let frame: SignalingModel = serde_json::from_str(&text).unwrap();
    assert_eq!(
        frame.signaling_type,
        SignalingType::ExecutionProgressUpdated
    );
    frame.get_data::<ExecLifecyclePayload>().unwrap()
}

/// A started command is announced to whoever asked for it, carrying how the
/// host would reclaim it — the fact an upstream previously had to infer from
/// silence and a clock.
#[tokio::test]
async fn a_started_command_is_announced_with_its_containment_identity() {
    let (ctx, _) = make_router_ctx().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _link = ctx.upstreams.register("browser-link".into(), false, tx);
    assert!(ctx.upstreams.claim("conn-1", "browser-link"));
    send_exec_lifecycle(
        &ctx,
        "gen-1",
        Some("conn-1".to_string()),
        ExecLifecycleEvent::Accepted {
            containment_identity: Some("pgid:4242".to_string()),
        },
    );

    let payload = expect_lifecycle(&mut rx);
    assert_eq!(payload.execution_generation, "gen-1");
    assert_eq!(
        payload.event,
        ExecLifecycleEvent::Accepted {
            containment_identity: Some("pgid:4242".to_string()),
        }
    );
}

/// A heartbeat carries the host's own elapsed time rather than a wall clock or
/// a sequence, so nothing downstream has to reconcile two clocks or survive a
/// counter resetting.
#[tokio::test]
async fn a_heartbeat_carries_elapsed_time_and_nothing_else() {
    let (ctx, _) = make_router_ctx().await;
    let (connection, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.edge_exec_pending.lock().unwrap().insert(
        "gen-1".into(),
        super::EdgeExecRoute {
            connection,
            worker: None,
        },
    );
    send_exec_lifecycle(
        &ctx,
        "gen-1",
        None,
        ExecLifecycleEvent::Heartbeat { running_ms: 12_345 },
    );
    assert_eq!(
        expect_lifecycle(&mut rx).event,
        ExecLifecycleEvent::Heartbeat { running_ms: 12_345 }
    );
}

#[test]
fn signaling_scheme_is_tls_recognizes_secure_schemes() {
    assert!(signaling_scheme_is_tls(
        "wss://sig.example/api/desk/signaling"
    ));
    assert!(signaling_scheme_is_tls("HTTPS://sig.example"));
    assert!(!signaling_scheme_is_tls(
        "ws://sig.example/api/desk/signaling"
    ));
    assert!(!signaling_scheme_is_tls("http://sig.example"));
    // Malformed / schemeless fails closed to plaintext, so the guard requires
    // TLS for a public target rather than assuming it is secure.
    assert!(!signaling_scheme_is_tls("sig.example:8443"));
    assert!(!signaling_scheme_is_tls(""));
}

#[test]
fn guard_and_clean_signaling_url_catches_control_prefixed_literal() {
    // A control-char (U+007F) prefix makes URL parsing fail, but the dial strips
    // it via `char::is_control`, cleaning up into a metadata IP-literal dial. The
    // guard must judge the CLEANED string, so this is refused, not deferred.
    assert!(
        guard_and_clean_signaling_url("\u{7f}ws://169.254.169.254/api/desk/signaling", true)
            .is_err(),
        "control-prefixed metadata literal must be refused after cleaning"
    );
    // Public plaintext literal with a control prefix is likewise refused under
    // enforcement (the cleaned `ws://` dial would otherwise leak the token).
    assert!(
        guard_and_clean_signaling_url("\u{7f}ws://203.0.113.5/api/desk/signaling", true).is_err(),
        "control-prefixed public plaintext literal must be refused"
    );
    // A clean legitimate wss literal / domain passes and returns the dial URL.
    assert_eq!(
        guard_and_clean_signaling_url("  wss://sig.example/api/desk/signaling  ", true).as_deref(),
        Ok("wss://sig.example/api/desk/signaling")
    );
    // Same public literal over TLS is fine.
    assert!(guard_and_clean_signaling_url("wss://203.0.113.5/api", true).is_ok());
    // A fragment is stripped from the dialed URL (the token query is appended
    // later and must not land in a fragment).
    assert_eq!(
        guard_and_clean_signaling_url("wss://sig.example/api#frag", true).as_deref(),
        Ok("wss://sig.example/api")
    );
}

#[test]
fn signaling_url_logging_omits_the_entire_query() {
    let out = redact_token_in_url(
        "wss://sig.example/api/desk/signaling?token=SECRET123&repository_url=PRIVATE_REPO&grant_session_id=GRANT_SECRET&probe=1",
    );
    assert_eq!(out, "wss://sig.example/api/desk/signaling");
    for secret in ["SECRET123", "PRIVATE_REPO", "GRANT_SECRET"] {
        assert!(!out.contains(secret));
    }
}

#[test]
fn redact_token_in_url_is_noop_without_token_or_query() {
    assert_eq!(
        redact_token_in_url("wss://sig.example/api/desk/signaling"),
        "wss://sig.example/api/desk/signaling"
    );
    // A malformed URL is logged as a fixed placeholder (nothing from it emitted).
    assert_eq!(redact_token_in_url("not a url"), "<unparseable url>");
}

#[test]
fn redact_token_in_url_fails_safe_on_unparseable_url_with_credentials() {
    // An unparseable URL must never be logged verbatim: neither a token in the
    // query/fragment nor userinfo credentials may survive. A control char (U+007F)
    // makes parsing fail while the string still carries both.
    for raw in [
        "\u{7f}ws://169.254.169.254/api?token=SECRET123&probe=1",
        "\u{7f}wss://user:s3cret@sig.example/api",
    ] {
        let out = redact_token_in_url(raw);
        assert_eq!(
            out, "<unparseable url>",
            "must be a fixed placeholder: {out}"
        );
    }
}

#[test]
fn redact_token_in_url_masks_token_in_fragment_and_userinfo() {
    // A token pushed into the fragment (e.g. by an appended query after a `#`)
    // must not survive: the fragment is dropped entirely.
    let frag = redact_token_in_url("wss://sig.example/api#x?token=SECRET123&probe=1");
    assert!(
        !frag.contains("SECRET123"),
        "fragment token must not appear: {frag}"
    );
    // Userinfo and the entire query are stripped.
    let ui = redact_token_in_url("wss://user:s3cret@sig.example/api?token=SECRET123");
    assert!(!ui.contains("SECRET123"), "token must not appear: {ui}");
    assert!(!ui.contains("s3cret"), "userinfo must not appear: {ui}");
    assert!(
        !ui.contains("user@") && !ui.contains("user:"),
        "userinfo stripped: {ui}"
    );
}

fn bare_request_remote() -> SignalingModel {
    let data = serde_json::to_value(RequestRemoteModel::default()).unwrap();
    SignalingModel::new(
        "req-1",
        SignalingType::RequestRemoteAccess,
        Some("browser-1".to_string()),
        Some("host-1".to_string()),
        Some(data),
        None,
    )
}

fn stamped_request_remote(authz: RequestRemoteAuthz) -> SignalingModel {
    let wrapper = AuthorizedRequestRemote {
        inner: serde_json::to_value(RequestRemoteModel::default()).unwrap(),
        authz,
    };
    SignalingModel::new(
        "req-1",
        SignalingType::RequestRemoteAccess,
        Some("browser-1".to_string()),
        Some("host-1".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    )
}

fn authz(ceiling: Option<SecuritySettings>) -> RequestRemoteAuthz {
    RequestRemoteAuthz {
        version: REQUEST_REMOTE_AUTHZ_VERSION,
        access_ceiling: ceiling,
        grant_session_id: None,
        generation: 0,
        actor: desk_signal_facade::model::request_remote_authz::ActorSummary::unknown(),
        request_id: "req-1".to_string(),
        audience: RR_AUDIENCE.to_string(),
        expires_at: Some("2999-01-01T00:00:00Z".to_string()),
    }
}

#[test]
fn only_the_manager_syncs_are_manager_only() {
    for t in [
        SignalingType::SupportCodeIssued,
        SignalingType::RevokeAccessGrant,
        SignalingType::UpdateAiAgentSettings,
        SignalingType::SyncCommandBlocklist,
        SignalingType::SyncCommandTemplates,
    ] {
        assert!(is_manager_only(t), "{t:?}");
    }
    // AI device operations are accepted from every configured central.
    for t in [
        SignalingType::ExecuteEdgePlan,
        SignalingType::InvokeRemoteTool,
        SignalingType::RequestSupportCode,
        SignalingType::RevokeSupportCode,
        SignalingType::RequestRemoteAccess,
        SignalingType::Offer,
    ] {
        assert!(!is_manager_only(t), "{t:?}");
    }
}

#[test]
fn request_remote_bare_is_dropped() {
    // Anti-downgrade anchor: the central always stamps, so a bare request on
    // that link is forged / a stripped stamp and must be dropped.
    match gate_request_remote_frame(bare_request_remote(), RR_AUDIENCE, RR_NOW) {
        RequestRemoteGateOutcome::Drop(_) => {}
        RequestRemoteGateOutcome::Pass(..) => panic!("bare central RequestRemoteAccess must drop"),
    }
}

#[test]
fn request_remote_stamp_failing_validation_is_dropped() {
    // Wrong audience → validate() fails → drop.
    match gate_request_remote_frame(
        stamped_request_remote(authz(None)),
        "some-other-host",
        RR_NOW,
    ) {
        RequestRemoteGateOutcome::Drop(_) => {}
        RequestRemoteGateOutcome::Pass(..) => panic!("audience mismatch must drop"),
    }
}

#[test]
fn request_remote_valid_owner_stamp_passes_and_unwraps() {
    // A valid owner stamp (no ceiling) unwraps to a bare RequestRemoteAccess and
    // carries the validated stamp; the inner payload is restored.
    match gate_request_remote_frame(stamped_request_remote(authz(None)), RR_AUDIENCE, RR_NOW) {
        RequestRemoteGateOutcome::Pass(unwrapped, a) => {
            assert_eq!(a.access_ceiling, None);
            // The inner frame parses back as a plain RequestRemoteModel (no
            // authz/inner wrapper left).
            assert!(unwrapped.get_data::<RequestRemoteModel>().is_ok());
        }
        _ => panic!("valid owner stamp must pass with its authz"),
    }
}

#[test]
fn request_remote_valid_grant_stamp_passes_with_ceiling() {
    let ceiling = SecuritySettings {
        allow_terminal: Some(true),
        ..SecuritySettings::default()
    };
    match gate_request_remote_frame(
        stamped_request_remote(authz(Some(ceiling.clone()))),
        RR_AUDIENCE,
        RR_NOW,
    ) {
        RequestRemoteGateOutcome::Pass(_, a) => {
            assert_eq!(a.access_ceiling, Some(ceiling));
        }
        _ => panic!("valid grant stamp must pass with its ceiling"),
    }
}

fn start_terminal_session() -> desk_signal_facade::model::terminal::StartTerminalSession {
    desk_signal_facade::model::terminal::StartTerminalSession {
        org_id: None,
        session_target_id: None,
        command: "cmd.exe".to_string(),
        device_id: None,
        grant_session_id: None,
    }
}

fn bare_start_terminal() -> SignalingModel {
    SignalingModel::new(
        "req-1",
        SignalingType::StartTerminal,
        Some("browser-1".to_string()),
        Some("host-1".to_string()),
        Some(serde_json::to_value(start_terminal_session()).unwrap()),
        None,
    )
}

fn stamped_start_terminal(authz: RequestRemoteAuthz) -> SignalingModel {
    let wrapper = AuthorizedTerminalStart {
        inner: serde_json::to_value(start_terminal_session()).unwrap(),
        authz,
    };
    SignalingModel::new(
        "req-1",
        SignalingType::StartTerminal,
        Some("browser-1".to_string()),
        Some("host-1".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    )
}

#[test]
fn start_terminal_bare_is_dropped() {
    // Terminal mirrors RequestRemoteAccess: the central always stamps, so a bare
    // StartTerminal on that link is forged / a stripped stamp and must drop.
    match gate_start_terminal_frame(bare_start_terminal(), RR_AUDIENCE, RR_NOW) {
        RequestRemoteGateOutcome::Drop(_) => {}
        RequestRemoteGateOutcome::Pass(..) => panic!("bare central StartTerminal must drop"),
    }
}

#[test]
fn start_terminal_stamp_failing_validation_is_dropped() {
    match gate_start_terminal_frame(
        stamped_start_terminal(authz(None)),
        "some-other-host",
        RR_NOW,
    ) {
        RequestRemoteGateOutcome::Drop(_) => {}
        RequestRemoteGateOutcome::Pass(..) => panic!("terminal audience mismatch must drop"),
    }
}

#[test]
fn start_terminal_valid_owner_stamp_passes_and_unwraps() {
    match gate_start_terminal_frame(stamped_start_terminal(authz(None)), RR_AUDIENCE, RR_NOW) {
        RequestRemoteGateOutcome::Pass(unwrapped, a) => {
            assert_eq!(a.access_ceiling, None);
            // The inner frame parses back as a plain StartTerminalSession.
            assert!(
                unwrapped
                    .get_data::<desk_signal_facade::model::terminal::StartTerminalSession>()
                    .is_ok()
            );
        }
        _ => panic!("valid owner terminal stamp must pass with its authz"),
    }
}

#[test]
fn start_terminal_valid_grant_stamp_passes_with_ceiling() {
    let ceiling = SecuritySettings {
        allow_terminal: Some(true),
        ..SecuritySettings::default()
    };
    match gate_start_terminal_frame(
        stamped_start_terminal(authz(Some(ceiling.clone()))),
        RR_AUDIENCE,
        RR_NOW,
    ) {
        RequestRemoteGateOutcome::Pass(_, a) => {
            assert_eq!(a.access_ceiling, Some(ceiling));
        }
        _ => panic!("valid grant terminal stamp must pass with its ceiling"),
    }
}

#[test]
fn manager_link_should_connect_requires_config_and_not_disabled() {
    let url = Some("wss://manager.example/api/desk/signaling".to_string());
    let token = Some("tok".to_string());

    // Configured + enabled (None or Some(true)) -> connect. This gate is shared
    // by the always-on manager upstream, the support upstream, and the audit
    // sink, so all three agree.
    assert!(manager_link_should_connect(&url, &token, None));
    assert!(manager_link_should_connect(&url, &token, Some(true)));

    // Explicitly disabled -> never connect, even with full config (cold-start
    // with manager_enabled=false keeps both the manager and support upstreams
    // parked).
    assert!(!manager_link_should_connect(&url, &token, Some(false)));

    // Missing / empty url or token -> never connect regardless of the toggle.
    assert!(!manager_link_should_connect(&None, &token, None));
    assert!(!manager_link_should_connect(&url, &None, None));
    assert!(!manager_link_should_connect(
        &Some(String::new()),
        &token,
        None
    ));
    assert!(!manager_link_should_connect(
        &url,
        &Some(String::new()),
        None
    ));
}

#[test]
fn remote_access_central_link_uses_service_daemon_loopback() {
    assert_eq!(
        select_remote_access_central_link(false, false, &StartupMode::Default),
        RemoteAccessCentralLink::Local
    );
    assert_eq!(
        select_remote_access_central_link(false, false, &StartupMode::ServiceDaemon),
        RemoteAccessCentralLink::Local
    );
    assert_eq!(
        select_remote_access_central_link(false, false, &StartupMode::DeskServer),
        RemoteAccessCentralLink::None
    );
    assert_eq!(
        select_remote_access_central_link(false, true, &StartupMode::ServiceDaemon),
        RemoteAccessCentralLink::RemoteSignal
    );
    assert_eq!(
        select_remote_access_central_link(true, true, &StartupMode::ServiceDaemon),
        RemoteAccessCentralLink::Manager
    );
}

pub(super) async fn make_router_ctx() -> (RouterContext, crate::daemon::upstreams::TestUpstream) {
    let pc_registry = PcRegistry::new();
    let upstreams = pc_registry.upstreams.clone();
    let socket = crate::daemon::upstreams::TestUpstream::new(&upstreams, "test-center");
    let shared = SharedSettings::from(Settings::default());
    let settings = web::Data::new(shared);
    let settings_coordinator = Arc::new(
        crate::model::settings_coordinator::SettingsCoordinator::from_settings(
            settings.clone().into_inner(),
        )
        .await,
    );
    let (worker_mgr, _rx) = WorkerManager::new(settings.clone(), pc_registry.clone());
    let ctx = RouterContext {
        exec_capacity: Arc::new(crate::daemon::exec_capacity::ExecCapacity::new()),
        exec_output_reads: Default::default(),
        upstreams,
        connection_tx: Some(socket.sender.clone()),
        exec_ledger: Arc::new(
            crate::daemon::exec_ledger::ExecLedger::open_in_memory()
                .await
                .expect("in-memory ledger"),
        ),
        pc_registry,
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::Local,
        peer_server_api_version: None,
        file_recovery_authority: Some("test-center".into()),
        manager_credential_link: None,
        exec_pty_link: None,
        receives_secrets: false,

        settings,
        settings_coordinator: Arc::clone(&settings_coordinator),
        policy: crate::model::policy_access::PolicyAccess::authoritative(Arc::clone(
            &settings_coordinator,
        )),
        host_control_hub: Arc::new(HostControlHub::new_local()),
        worker_mgr,
        virtual_display: None,
        physical_display: Arc::new(
            crate::daemon::physical_display::PhysicalDisplaySupervisor::new(),
        ),
        remote_read: None,
        exec_supported: false,
        exec_approvals: Arc::new(crate::daemon::exec_approval::PendingApprovalStore::new()),
        command_templates: Arc::new(crate::daemon::command_templates::CommandTemplateCache::new()),
        command_blocklist: Arc::new(crate::daemon::command_blocklist::CommandBlocklistCache::new()),
        audit: Arc::new(LogAuditSink),
        inbound_authz: None,
        inbound_request_remote_authz: None,
        inbound_start_terminal_authz: None,
        edge_exec_pending: Default::default(),
        support_link_state: Arc::new(crate::daemon::support_link_state::SupportLinkState::new()),
    };
    (ctx, socket)
}

#[test]
fn ordinary_execution_completed_is_not_consumed_as_edge_exec() {
    let pending = super::EdgeExecPending::default();
    assert!(
        super::take_edge_exec_correlation(&pending, "browser-exec").is_none(),
        "an ordinary ExecutionCompleted must continue to the browser forwarding branch"
    );
    let (connection, _rx) = tokio::sync::mpsc::unbounded_channel();
    pending.lock().unwrap().insert(
        "central-exec".into(),
        super::EdgeExecRoute {
            connection,
            worker: None,
        },
    );
    assert!(super::take_edge_exec_correlation(&pending, "central-exec").is_some());
    assert!(super::take_edge_exec_correlation(&pending, "central-exec").is_none());
}

/// Worker-bound signaling without `from_connection_id` is dropped
/// inside `route()` (the per-type helper logs and returns Ok). The
/// dispatcher therefore returns cleanly with no IPC send. Pinning
/// this guards against a regression where `route()` would surface
/// a missing-id case as a `RouterError` and noisily warn-spam.
#[tokio::test]
async fn drops_worker_bound_message_without_from_connection_id() {
    let (router_ctx, _out_tx) = make_router_ctx().await;

    let model = SignalingModel::new(
        "req-1",
        SignalingType::SetPrivateScreenVisibility,
        None,
        None,
        None,
        None,
    );
    let text = serde_json::to_string(&model).unwrap();
    handle_inbound_signaling_text(text, &router_ctx).await;
}

/// Malformed JSON arriving on the WS is dropped with a warning
/// rather than crashing the proxy loop.
#[tokio::test]
async fn drops_malformed_json() {
    let (router_ctx, _out_tx) = make_router_ctx().await;
    handle_inbound_signaling_text("{ this is not valid json".to_string(), &router_ctx).await;
}

fn error_frame(code: i32, msg: &str) -> String {
    let model = SignalingModel::error(
        "manager-handshake",
        SignalingType::Error,
        None,
        Some("conn-1".to_string()),
        DeskErrorCode::from_wire(code),
        msg,
    )
    .unwrap();
    serde_json::to_string(&model).unwrap()
}

/// `fatal_registration_reject` recognises exactly the fatal registration codes
/// allowed for each `AdmissionOrigin` and rejects peer-spoofed `Error` frames.
#[test]
fn fatal_registration_reject_matches_only_quota_codes() {
    let manager_origin = crate::daemon::pc_manager::AdmissionOrigin::Manager(
        crate::daemon::manager_credential_scope::CredentialFingerprint::from_token("manager-token"),
    );
    let remote_origin = crate::daemon::pc_manager::AdmissionOrigin::RemoteSignal;
    let local_origin = crate::daemon::pc_manager::AdmissionOrigin::Local;

    let quota = serde_json::from_str::<SignalingModel>(&error_frame(
        DeskErrorCode::DEVICE_QUOTA_EXCEEDED.code(),
        "full",
    ))
    .unwrap();
    assert_eq!(
        fatal_registration_reject(&quota, &manager_origin),
        Some((
            DeskErrorCode::DEVICE_QUOTA_EXCEEDED.code(),
            "full".to_string()
        ))
    );
    assert_eq!(fatal_registration_reject(&quota, &remote_origin), None);
    assert_eq!(fatal_registration_reject(&quota, &local_origin), None);

    let missing = serde_json::from_str::<SignalingModel>(&error_frame(
        DeskErrorCode::DEVICE_CLIENT_ID_REQUIRED.code(),
        "no id",
    ))
    .unwrap();
    assert!(fatal_registration_reject(&missing, &manager_origin).is_some());
    assert!(fatal_registration_reject(&missing, &remote_origin).is_none());

    // A different error code is not fatal.
    let other = serde_json::from_str::<SignalingModel>(&error_frame(
        DeskErrorCode::PERMISSION_ERROR.code(),
        "denied",
    ))
    .unwrap();
    assert_eq!(fatal_registration_reject(&other, &manager_origin), None);

    // A non-Error frame is never fatal.
    let normal = SignalingModel::new(
        "r",
        SignalingType::RequestRemoteAccess,
        None,
        None,
        None,
        None,
    );
    assert_eq!(fatal_registration_reject(&normal, &manager_origin), None);
}

#[test]
fn manager_host_reconnect_delay_has_frozen_bounds() {
    assert_eq!(manager_host_reconnect_delay(0, 0), Duration::from_secs(5));
    assert_eq!(
        manager_host_reconnect_delay(2, 10_000),
        Duration::from_secs(30)
    );
    assert_eq!(
        manager_host_reconnect_delay(100, 20_000),
        Duration::from_secs(80)
    );
}

#[test]
fn suspended_recovery_delay_has_frozen_bounds() {
    assert_eq!(suspended_recovery_delay(0, 0), Duration::from_secs(60));
    assert_eq!(
        suspended_recovery_delay(1, 30_000),
        Duration::from_secs(150)
    );
    assert_eq!(
        suspended_recovery_delay(100, 30_000),
        Duration::from_secs(330)
    );
}

#[test]
fn suspended_recovery_attempt_advances_across_explicit_rejections() {
    let mut attempt = 0;
    assert_eq!(
        next_suspended_recovery_delay(&mut attempt, 0),
        Duration::from_secs(60)
    );
    assert_eq!(
        next_suspended_recovery_delay(&mut attempt, 0),
        Duration::from_secs(120)
    );
    assert_eq!(
        next_suspended_recovery_delay(&mut attempt, 0),
        Duration::from_secs(240)
    );
    assert_eq!(
        next_suspended_recovery_delay(&mut attempt, 0),
        Duration::from_secs(300)
    );
    assert_eq!(attempt, 4);
}

#[test]
fn credential_expiry_reconnect_delay_has_frozen_bounds() {
    assert_eq!(credential_expiry_reconnect_delay(0), Duration::from_secs(5));
    assert_eq!(
        credential_expiry_reconnect_delay(60_000),
        Duration::from_secs(65)
    );
    assert_eq!(
        credential_expiry_reconnect_delay(u64::MAX),
        Duration::from_secs(65)
    );
}

#[test]
fn ten_thousand_expiry_redials_fit_the_frozen_one_second_bucket_gate() {
    let mut buckets = std::collections::BTreeMap::<u64, u16>::new();
    for host in 0..10_000 {
        let sample = (host * 60_001) / 10_000;
        let delay = credential_expiry_reconnect_delay(lease_expiry_reconnect_jitter_ms(sample));
        *buckets.entry(delay.as_secs()).or_default() += 1;
    }
    assert!(buckets.into_values().all(|count| count <= 250));
}

#[test]
fn host_population_jitter_windows_can_meet_all_frozen_one_second_bucket_gates() {
    fn evenly_spaced_sample(host: u64, window_ms: u64) -> u64 {
        (host * window_ms) / 10_000
    }

    fn peak(delays: impl IntoIterator<Item = Duration>) -> usize {
        let mut counts = std::collections::BTreeMap::<u64, usize>::new();
        for delay in delays {
            *counts.entry(delay.as_secs()).or_default() += 1;
        }
        counts.into_values().max().unwrap_or_default()
    }

    assert!(
        peak((0..10_000).map(accelerated_probe_phase)) <= 1_500,
        "accelerated probe"
    );
    assert!(
        peak((0..10_000).map(|host| {
            let sample = evenly_spaced_sample(host, 20_001);
            manager_host_reconnect_delay(0, manager_reconnect_jitter_ms(sample))
        })) <= 750,
        "ordinary reconnect"
    );
    assert!(
        peak((0..10_000).map(|host| {
            let sample = evenly_spaced_sample(host, 30_001);
            suspended_recovery_delay(0, suspended_recovery_jitter_ms(sample))
        })) <= 500,
        "suspended recovery"
    );
    assert!(
        peak((0..10_000).map(|host| {
            let sample = evenly_spaced_sample(host, 60_001);
            credential_expiry_reconnect_delay(lease_expiry_reconnect_jitter_ms(sample))
        })) <= 250,
        "lease-expiry reconnect"
    );
}

#[test]
fn accelerated_probe_phase_is_between_one_and_ten_seconds() {
    assert_eq!(accelerated_probe_phase(0), Duration::from_secs(1));
    assert_eq!(accelerated_probe_phase(9), Duration::from_secs(10));
    assert_eq!(accelerated_probe_phase(10), Duration::from_secs(1));
}

/// On the manager link (flag enabled) a device-quota `Error` frame yields a
/// `FatalReject` outcome; with the flag disabled (loopback / relay) the same
/// frame is treated as transient and the loop continues.
#[tokio::test]
async fn quota_error_is_fatal_only_on_manager_link() {
    let (router_ctx, _out_tx) = make_router_ctx().await;
    let manager_ctx = manager_link_ctx(&router_ctx).await;
    let remote_ctx = RouterContext {
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::RemoteSignal,
        ..router_ctx.clone()
    };
    let text = error_frame(DeskErrorCode::DEVICE_QUOTA_EXCEEDED.code(), "full");

    let enabled = handle_inbound_signaling_text(text.clone(), &manager_ctx).await;
    assert_eq!(
        enabled,
        InboundOutcome::FatalReject {
            error_code: DeskErrorCode::DEVICE_QUOTA_EXCEEDED.code(),
            message: "full".to_string(),
        }
    );

    // Same frame on Local or RemoteSignal: not fatal.
    assert_eq!(
        handle_inbound_signaling_text(text.clone(), &router_ctx).await,
        InboundOutcome::Continue
    );
    assert_eq!(
        handle_inbound_signaling_text(text, &remote_ctx).await,
        InboundOutcome::Continue
    );
}

/// Daemon-owned RequestRemoteAccess without `from_connection_id` does
/// not crash the dispatcher — the router's `handle_request_remote`
/// returns the per-handler error which we log and return.
#[tokio::test]
async fn handles_router_error_without_panic() {
    let (router_ctx, _out_tx) = make_router_ctx().await;

    let model = SignalingModel::new(
        "req-2",
        SignalingType::RequestRemoteAccess,
        None, // missing from_connection_id triggers handler error
        None,
        None,
        None,
    );
    let text = serde_json::to_string(&model).unwrap();
    handle_inbound_signaling_text(text, &router_ctx).await;
}

/// Worker-bound signaling with `from_connection_id` reaches the
/// typed `send_to_worker` path. Without an active worker the call
/// errors inside `route()` (logged), but the dispatcher must still
/// return cleanly. The successful-forward case is covered by
/// per-variant round-trip tests in `desk-ipc-protocol`.
#[tokio::test]
async fn worker_owned_with_from_connection_id_does_not_panic() {
    let (router_ctx, _out_tx) = make_router_ctx().await;

    let model = SignalingModel::new(
        "req-3",
        SignalingType::SetPrivateScreenVisibility,
        Some("conn-x".to_string()),
        None,
        None,
        None,
    );
    let text = serde_json::to_string(&model).unwrap();
    handle_inbound_signaling_text(text, &router_ctx).await;
}

fn command_template_sync_text() -> String {
    use desk_agent_protocol::command_template::{
        COMMAND_TEMPLATE_SYNC_EPOCH, COMMAND_TEMPLATE_SYNC_VERSION, CommandTemplateSyncPayload,
        SyncedCommandTemplate,
    };
    use desk_agent_protocol::exec::ExecEffect;
    let payload = CommandTemplateSyncPayload {
        version: COMMAND_TEMPLATE_SYNC_VERSION,
        templates: vec![SyncedCommandTemplate {
            template_id: "get_disk".into(),
            argv: vec!["Get-Disk".into()],
            effect: ExecEffect::ReadOnly,
            containment: Default::default(),
        }],
        command_template_revision: Some(1),
        epoch: COMMAND_TEMPLATE_SYNC_EPOCH,
    };
    let model = SignalingModel::new(
        "rs",
        SignalingType::SyncCommandTemplates,
        None,
        None,
        Some(serde_json::to_value(payload).unwrap()),
        None,
    );
    serde_json::to_string(&model).unwrap()
}

/// A `CommandTemplateSync` from a non-central source is dropped by the source
/// gate (the operator-template cache stays empty); from the trusted-central
/// link it is applied. This is the forged-sync rejection guarantee.
#[tokio::test]
async fn command_template_sync_is_accepted_only_on_the_manager_link() {
    let (router_ctx, _out_tx) = make_router_ctx().await;

    // Any link other than the manager link: dropped.
    handle_inbound_signaling_text(command_template_sync_text(), &router_ctx).await;
    assert_eq!(router_ctx.command_templates.len(), 0);

    // The manager link: applied.
    let manager_ctx = manager_link_ctx(&router_ctx).await;
    handle_inbound_signaling_text(command_template_sync_text(), &manager_ctx).await;
    assert_eq!(router_ctx.command_templates.len(), 1);
}

async fn manager_link_ctx(base: &RouterContext) -> RouterContext {
    let scopes = crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry::default();
    let link = scopes.begin_link("manager-token").await;
    let fingerprint = link.fingerprint();
    RouterContext {
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::Manager(fingerprint),
        manager_credential_link: Some(link),
        ..base.clone()
    }
}

/// A current daemon applies a current-epoch sync, ignores a payload whose version
/// is outside the supported range (a future version reaching this older daemon),
/// and drops a pre-narrowing (epoch 0) frame at the epoch floor — each leaving the
/// prior applied set intact.
#[tokio::test]
async fn command_template_sync_applies_current_epoch_and_ignores_unknown_version() {
    use desk_agent_protocol::command_template::{
        COMMAND_TEMPLATE_SYNC_EPOCH, COMMAND_TEMPLATE_SYNC_VERSION, CommandTemplateSyncPayload,
        SyncedCommandTemplate,
    };
    use desk_agent_protocol::exec::ExecEffect;
    let (base_ctx, _out_tx) = make_router_ctx().await;
    let router_ctx = manager_link_ctx(&base_ctx).await;

    let make_text = |version: u16, epoch: u16, revision: Option<i64>| {
        let payload = CommandTemplateSyncPayload {
            version,
            templates: vec![SyncedCommandTemplate {
                template_id: "get_disk".into(),
                argv: vec!["Get-Disk".into()],
                effect: ExecEffect::ReadOnly,
                containment: Default::default(),
            }],
            command_template_revision: revision,
            epoch,
        };
        let model = SignalingModel::new(
            "rs",
            SignalingType::SyncCommandTemplates,
            None,
            None,
            Some(serde_json::to_value(payload).unwrap()),
            None,
        );
        serde_json::to_string(&model).unwrap()
    };

    // A current-epoch sync on the manager link is applied.
    handle_inbound_signaling_text(
        make_text(
            COMMAND_TEMPLATE_SYNC_VERSION,
            COMMAND_TEMPLATE_SYNC_EPOCH,
            Some(3),
        ),
        &router_ctx,
    )
    .await;
    assert_eq!(router_ctx.command_templates.len(), 1);
    assert_eq!(router_ctx.command_templates.revision(), Some(3));

    // An unsupported future version is ignored — the cache keeps the prior apply.
    handle_inbound_signaling_text(
        make_text(99, COMMAND_TEMPLATE_SYNC_EPOCH, Some(5)),
        &router_ctx,
    )
    .await;
    assert_eq!(router_ctx.command_templates.len(), 1);
    assert_eq!(router_ctx.command_templates.revision(), Some(3));

    // A pre-narrowing (epoch 0) frame is dropped by the epoch floor even from a
    // trusted source — it can never re-widen the narrowed cache.
    handle_inbound_signaling_text(
        make_text(COMMAND_TEMPLATE_SYNC_VERSION, 0, Some(9)),
        &router_ctx,
    )
    .await;
    assert_eq!(router_ctx.command_templates.revision(), Some(3));
}

// ====== Source-gated authorization wrapper ======

use desk_agent_protocol::authz::{
    AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthzActor, AuthzDevice,
};
use desk_agent_protocol::{AgentScope, RiskLevel};

fn block(request_id: &str, audience: &str) -> AuthorizationBlock {
    AuthorizationBlock {
        snapshot_input: None,
        file_recovery_registration: None,
        version: AUTHORIZATION_BLOCK_VERSION,
        scope: AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        orchestrator_grants: vec!["ai.agent".to_string()],
        max_risk: RiskLevel::Low,
        exec_admission_policy: desk_agent_protocol::authz::ExecAdmissionPolicy::TemplateOnly,
        actor: AuthzActor { user_id: Some(1) },
        device: AuthzDevice { device_id: Some(2) },
        request_id: request_id.to_string(),
        session_id: None,
        expires_at: Some("2999-01-01T00:00:00Z".to_string()),
        issuer: "manager".to_string(),
        audience: audience.to_string(),
        signature: None,
    }
}

fn wrapped_ai_model(request_id: &str, audience: &str) -> SignalingModel {
    let wrapper = AuthorizedControlPayload {
        inner: serde_json::json!({"operation": "read_system_info"}),
        authz: block(request_id, audience),
    };
    SignalingModel::new(
        request_id,
        SignalingType::InvokeAgentCapability,
        Some("browser-conn".to_string()),
        Some("server-conn".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    )
}

fn bare_ai_model(request_id: &str) -> SignalingModel {
    let inner = serde_json::json!({"operation": "read_system_info"});
    SignalingModel::new(
        request_id,
        SignalingType::InvokeAgentCapability,
        Some("browser-conn".to_string()),
        Some("server-conn".to_string()),
        Some(serde_json::to_value(&inner).unwrap()),
        None,
    )
}

const NOW: &str = "2026-06-14T00:00:00Z";

#[test]
fn non_ai_frame_passes_through_any_source() {
    let model = SignalingModel::new(
        "r",
        SignalingType::Offer,
        Some("c".to_string()),
        None,
        None,
        None,
    );
    assert!(matches!(
        gate_authz_frame(model, "dev", NOW),
        AuthzGateOutcome::Pass(_, _)
    ));
}

#[test]
fn bare_ai_frame_is_dropped() {
    // The central brain always wraps AI control frames, so a bare one on the
    // trusted-central link is illegitimate and must be dropped rather than
    // falling through to the local default scope (which would bypass central
    // policy).
    let model = bare_ai_model("r1");
    assert!(matches!(
        gate_authz_frame(model, "dev", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

#[test]
fn computer_action_stop_requires_a_wrapper_and_exact_audience() {
    let mut bare = bare_ai_model("stop-1");
    bare.signaling_type = SignalingType::CancelComputerAction;
    assert!(matches!(
        gate_authz_frame(bare, "dev-1", NOW),
        AuthzGateOutcome::Drop(_)
    ));
    let mut wrapped = wrapped_ai_model("stop-1", "dev-1");
    wrapped.signaling_type = SignalingType::CancelComputerAction;
    assert!(matches!(
        gate_authz_frame(wrapped.clone(), "other-device", NOW),
        AuthzGateOutcome::Drop(_)
    ));
    assert!(matches!(
        gate_authz_frame(wrapped, "dev-1", NOW),
        AuthzGateOutcome::Pass(_, Some(_))
    ));
}

#[test]
fn stage_computer_action_payload_requires_wrapper_and_exact_audience() {
    let mut bare = bare_ai_model("stage-1");
    bare.signaling_type = SignalingType::StageComputerActionPayload;
    assert!(matches!(
        gate_authz_frame(bare, "dev-1", NOW),
        AuthzGateOutcome::Drop(_)
    ));
    let mut wrapped = wrapped_ai_model("stage-1", "dev-1");
    wrapped.signaling_type = SignalingType::StageComputerActionPayload;
    assert!(matches!(
        gate_authz_frame(wrapped.clone(), "other-device", NOW),
        AuthzGateOutcome::Drop(_)
    ));
    assert!(matches!(
        gate_authz_frame(wrapped, "dev-1", NOW),
        AuthzGateOutcome::Pass(_, Some(_))
    ));
}

// A ConfirmExec carrying the operator-promoted agent command, wrapped by the
// central brain exactly as `control_authorizer::build_wrapper_outcome` emits
// it. The same signature check applies on each trusted signaling link.
fn wrapped_confirm_exec_model(request_id: &str, audience: &str) -> SignalingModel {
    use desk_agent_protocol::exec::ConfirmExecData;
    use desk_agent_protocol::{AgentOperation, ExecInput, ExecTarget, OperationInput};
    let wrapper = AuthorizedControlPayload {
        inner: ConfirmExecData {
            operation: AgentOperation {
                risk_hint: None,
                input: OperationInput::Exec(ExecInput {
                    target: ExecTarget::Shell {
                        shell: "bash".to_string(),
                    },
                    command: "systemctl status nginx".to_string(),
                    cwd: Some("/srv".to_string()),
                    io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
                    timeout_ms: 0,
                    max_stdout_bytes: 0,
                    max_stderr_bytes: 0,
                    snapshot_roots: Vec::new(),
                    sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
                    run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
                }),
            },
            reason: Some("operator promoted a agent suggestion".to_string()),
        },
        authz: block(request_id, audience),
    };
    SignalingModel::new(
        request_id,
        SignalingType::PreviewExecution,
        Some("browser-conn".to_string()),
        Some("server-conn".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    )
}

#[test]
fn wrapped_confirm_exec_is_unwrapped_to_router() {
    // The end-to-end inbound path for an operator-promoted agent exec on a
    // trusted-central link: the wrapper validates, is stripped, and the bare
    // ConfirmExec plus its authorization block flow on to the router (which
    // re-classifies the command before any preview).
    let model = wrapped_confirm_exec_model("ce-1", "dev-1");
    match gate_authz_frame(model, "dev-1", NOW) {
        AuthzGateOutcome::Pass(unwrapped, Some(authz)) => {
            assert_eq!(unwrapped.signaling_type, SignalingType::PreviewExecution);
            // Unwrapped: the inner ConfirmExecData is now the frame data.
            let inner = unwrapped
                .get_data::<desk_agent_protocol::exec::ConfirmExecData>()
                .expect("inner ConfirmExecData");
            assert_eq!(
                inner.reason.as_deref(),
                Some("operator promoted a agent suggestion")
            );
            assert_eq!(authz.request_id, "ce-1");
            assert_eq!(authz.audience, "dev-1");
        }
        AuthzGateOutcome::Pass(_, None) => {
            panic!("trusted-central wrapper must carry its validated authz block")
        }
        AuthzGateOutcome::Drop(reason) => {
            panic!("trusted-central wrapped ConfirmExec must pass, dropped: {reason}")
        }
    }
}

// ====== EdgeExecRequest dedicated gate ======

fn edge_exec_validation_input() -> desk_agent_protocol::ExecInput {
    desk_agent_protocol::ExecInput {
        target: desk_agent_protocol::ExecTarget::Shell {
            shell: "powershell".into(),
        },
        command: "net stop spooler".into(),
        cwd: None,
        io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
        timeout_ms: 0,
        max_stdout_bytes: 0,
        max_stderr_bytes: 0,
        snapshot_roots: Vec::new(),
        sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    }
}

fn edge_exec_payload() -> desk_agent_protocol::edge_exec::EdgeExecRequestPayload {
    let template = desk_agent_protocol::command_template::SyncedCommandTemplate {
        template_id: "svc_restart".into(),
        argv: vec!["net".into(), "stop".into(), "spooler".into()],
        effect: desk_agent_protocol::exec::ExecEffect::Mutating,
        containment: Default::default(),
    };
    let draft = desk_diagnose_core::exec_classify::classify_command_with_all(
        &edge_exec_validation_input(),
        std::slice::from_ref(&template),
        desk_agent_protocol::exec_policy::builtin_blocklist(),
    )
    .draft
    .expect("operator template input classifies");
    desk_agent_protocol::edge_exec::EdgeExecRequestPayload::Agentic {
        plan: desk_agent_protocol::exec::ExecPlan::from_draft(
            desk_agent_protocol::exec::ExecRequestId("exec_task_1".into()),
            "a1",
            desk_agent_protocol::exec::ApprovalId("appr-1".into()),
            draft,
        ),
        validation_input: edge_exec_validation_input(),
        session_connection_id: Some("controller-1".into()),
        carrier_id: None,
        secrets: Default::default(),
    }
}

fn wrapped_edge_exec_model(request_id: &str, audience: &str) -> SignalingModel {
    let wrapper = AuthorizedControlPayload {
        inner: edge_exec_payload(),
        authz: block(request_id, audience),
    };
    SignalingModel::new(
        request_id,
        SignalingType::ExecuteEdgePlan,
        None,
        None,
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    )
}

#[test]
fn edge_exec_gate_passes_a_valid_wrapper_and_unwraps_the_payload() {
    let model = wrapped_edge_exec_model("a1", "dev-1");
    match gate_edge_exec_frame(model, "dev-1", NOW) {
        EdgeExecGateOutcome::Pass(unwrapped, authz) => {
            assert_eq!(authz.request_id, "a1");
            // The router decodes the unwrapped frame data as the source-tagged
            // payload, with the daemon-only validation input intact.
            let payload = unwrapped
                .get_data::<desk_agent_protocol::edge_exec::EdgeExecRequestPayload>()
                .expect("router decodes the inner payload");
            assert_eq!(payload, edge_exec_payload());
            let desk_agent_protocol::edge_exec::EdgeExecRequestPayload::Agentic {
                plan,
                validation_input,
                session_connection_id,
                ..
            } = payload;
            assert_eq!(plan.template_id, "svc_restart");
            assert_eq!(plan.execution_generation, "a1");
            assert_eq!(validation_input.command, "net stop spooler");
            assert_eq!(session_connection_id.as_deref(), Some("controller-1"));
        }
        other => panic!("expected Pass, got {other:?}"),
    }
}

#[test]
fn edge_exec_gate_denies_an_audience_mismatch() {
    // Validation fails (wrong audience) → a denied result is synthesized so
    // the central pending entry resolves, rather than a silent drop.
    let model = wrapped_edge_exec_model("a1", "dev-1");
    match gate_edge_exec_frame(model, "other-device", NOW) {
        EdgeExecGateOutcome::Denied { request_id, reason } => {
            assert_eq!(request_id, "a1");
            assert!(reason.contains("pep_rejected:authz"), "{reason}");
        }
        other => panic!("expected Denied, got {other:?}"),
    }
}

#[test]
fn edge_exec_gate_denies_a_malformed_wrapper() {
    // A EdgeExecRequest whose body is not an AuthorizedControlPayload is
    // still correlatable (it has a request_id) → denied, not dropped.
    let model = SignalingModel::new(
        "a1",
        SignalingType::ExecuteEdgePlan,
        None,
        None,
        Some(serde_json::json!({ "not": "a wrapper" })),
        None,
    );
    match gate_edge_exec_frame(model, "dev-1", NOW) {
        EdgeExecGateOutcome::Denied { request_id, reason } => {
            assert_eq!(request_id, "a1");
            assert!(reason.contains("malformed_wrapper"), "{reason}");
        }
        other => panic!("expected Denied, got {other:?}"),
    }
}

/// A malformed wrapper's receipt and drop reason name the decode failure's
/// category and position, never a value from the frame.
#[test]
fn a_malformed_wrapper_never_echoes_frame_content() {
    let frame = |signaling_type| {
        SignalingModel::new(
            "a1",
            signaling_type,
            None,
            None,
            Some(serde_json::json!({
                "authz": "sk-private-value",
                "inner": {"secrets": {"abcdefghijklmnop": "sk-private-value"}},
            })),
            None,
        )
    };
    match gate_edge_exec_frame(frame(SignalingType::ExecuteEdgePlan), "dev-1", NOW) {
        EdgeExecGateOutcome::Denied { reason, .. } => {
            assert!(reason.contains("malformed_wrapper:data error"), "{reason}");
            assert!(!reason.contains("sk-private-value"), "{reason}");
        }
        other => panic!("expected Denied, got {other:?}"),
    }
    match gate_optional_central_wrapper(frame(SignalingType::InvokeRemoteTool), "dev-1", NOW) {
        AuthzGateOutcome::Drop(reason) => {
            assert!(!reason.contains("sk-private-value"), "{reason}");
        }
        _ => panic!("expected Drop"),
    }
}

#[test]
fn edge_exec_gate_drops_an_uncorrelatable_request() {
    // No request_id → no result can be attributed → drop.
    let model = wrapped_edge_exec_model("", "dev-1");
    assert!(matches!(
        gate_edge_exec_frame(model, "dev-1", NOW),
        EdgeExecGateOutcome::Drop(_)
    ));
}

#[test]
fn valid_wrapper_is_unwrapped_to_inner() {
    let model = wrapped_ai_model("r1", "dev-1");
    match gate_authz_frame(model, "dev-1", NOW) {
        AuthzGateOutcome::Pass(m, _) => {
            // The forwarded model carries the bare inner payload (no authz).
            let obj = m.get_raw_data().as_ref().unwrap().as_object().unwrap();
            assert!(!obj.contains_key("authz"));
            assert_eq!(
                obj.get("operation").and_then(serde_json::Value::as_str),
                Some("read_system_info")
            );
        }
        AuthzGateOutcome::Drop(reason) => panic!("expected unwrap, dropped: {reason}"),
    }
}

#[test]
fn central_wrapper_with_wrong_audience_is_dropped() {
    let model = wrapped_ai_model("r1", "dev-1");
    assert!(matches!(
        gate_authz_frame(model, "other-device", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

#[test]
fn central_wrapper_expired_is_dropped() {
    let mut wrapper = AuthorizedControlPayload {
        inner: serde_json::json!({"operation": "read_system_info"}),
        authz: block("r1", "dev-1"),
    };
    wrapper.authz.expires_at = Some("2020-01-01T00:00:00Z".to_string());
    let model = SignalingModel::new(
        "r1",
        SignalingType::InvokeAgentCapability,
        Some("browser-conn".to_string()),
        Some("server-conn".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    );
    assert!(matches!(
        gate_authz_frame(model, "dev-1", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

#[test]
fn central_wrapper_request_id_mismatch_is_dropped() {
    // Frame request_id differs from the authz block's request_id.
    let wrapper = AuthorizedControlPayload {
        inner: serde_json::json!({"operation": "read_system_info"}),
        authz: block("inner-req", "dev-1"),
    };
    let model = SignalingModel::new(
        "frame-req",
        SignalingType::InvokeAgentCapability,
        Some("browser-conn".to_string()),
        Some("server-conn".to_string()),
        Some(serde_json::to_value(&wrapper).unwrap()),
        None,
    );
    assert!(matches!(
        gate_authz_frame(model, "dev-1", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

// ====== Optional-wrapper gate for central plumbing frames ======

fn remote_tool_request_value(request_id: &str) -> serde_json::Value {
    serde_json::json!({
        "request_id": request_id,
        "request": { "question": "why slow?" },
    })
}

fn bare_remote_tool_model(request_id: &str) -> SignalingModel {
    SignalingModel::new(
        request_id,
        SignalingType::InvokeRemoteTool,
        None,
        None,
        Some(remote_tool_request_value(request_id)),
        None,
    )
}

fn wrapped_remote_tool_model(
    frame_request_id: &str,
    block_request_id: &str,
    audience: &str,
) -> SignalingModel {
    let wrapper = serde_json::json!({
        "inner": remote_tool_request_value(frame_request_id),
        "authz": serde_json::to_value(block(block_request_id, audience)).unwrap(),
    });
    SignalingModel::new(
        frame_request_id,
        SignalingType::InvokeRemoteTool,
        None,
        None,
        Some(wrapper),
        None,
    )
}

#[test]
fn bare_central_plumbing_frame_passes_through() {
    // The enterprise-manager path emits a bare RemoteToolRequest; the trusted-
    // central link authentication is the trust anchor, so it passes through.
    let model = bare_remote_tool_model("r1");
    match gate_optional_central_wrapper(model, "dev-1", NOW) {
        AuthzGateOutcome::Pass(m, authz) => {
            assert!(authz.is_none(), "bare frame carries no authz block");
            let obj = m.get_raw_data().as_ref().unwrap().as_object().unwrap();
            assert!(obj.contains_key("request"));
        }
        AuthzGateOutcome::Drop(reason) => panic!("bare frame must pass, dropped: {reason}"),
    }
}

#[test]
fn wrapped_central_plumbing_frame_is_unwrapped_to_inner() {
    let model = wrapped_remote_tool_model("r1", "r1", "dev-1");
    match gate_optional_central_wrapper(model, "dev-1", NOW) {
        AuthzGateOutcome::Pass(m, authz) => {
            assert!(authz.is_some(), "validated wrapper yields an authz block");
            let obj = m.get_raw_data().as_ref().unwrap().as_object().unwrap();
            // Inner RemoteToolRequest is exposed bare to the router.
            assert!(!obj.contains_key("authz"));
            assert!(obj.contains_key("request"));
        }
        AuthzGateOutcome::Drop(reason) => panic!("expected unwrap, dropped: {reason}"),
    }
}

#[test]
fn wrapped_central_plumbing_frame_wrong_audience_is_dropped() {
    let model = wrapped_remote_tool_model("r1", "r1", "dev-1");
    assert!(matches!(
        gate_optional_central_wrapper(model, "other-device", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

#[test]
fn wrapped_central_plumbing_frame_request_id_mismatch_is_dropped() {
    // The authz block's request_id differs from the frame's request_id.
    let model = wrapped_remote_tool_model("frame-req", "inner-req", "dev-1");
    assert!(matches!(
        gate_optional_central_wrapper(model, "dev-1", NOW),
        AuthzGateOutcome::Drop(_)
    ));
}

// ====== Virtual display response routing ======

use desk_ipc_protocol::message::{VirtualDisplayModeData, VirtualDisplayModeResponsePayload};

#[test]
fn build_virtual_display_response_applied_emits_success_with_mode() {
    let payload = VirtualDisplayModeResponsePayload {
        connection_epoch: "epoch".to_string(),
        request_id: "req-42".to_string(),
        connection_id: "conn-7".to_string(),
        outcome: VirtualDisplayModeOutcome::Applied(VirtualDisplayModeData {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        }),
    };
    let model = build_virtual_display_response(payload, None).expect("build success model");
    assert_eq!(model.request_id, "req-42");
    assert_eq!(
        model.signaling_type as i32,
        SignalingType::DisplaySettingsChanged as i32
    );
    assert_eq!(model.to_connection_id.as_deref(), Some("conn-7"));
    let state = model
        .response_state
        .clone()
        .expect("success response carries state");
    assert_eq!(state.error_code, 0);
    // Serialise to JSON to verify the payload survives.
    let text = serde_json::to_string(&model).unwrap();
    assert!(
        text.contains("1920") && text.contains("1080") && text.contains("60"),
        "expected mode fields in serialised model, got {text}"
    );
}

#[test]
fn build_virtual_display_response_failed_emits_invalid_state_error() {
    let payload = VirtualDisplayModeResponsePayload {
        connection_epoch: "epoch".to_string(),
        request_id: "req-43".to_string(),
        connection_id: "conn-8".to_string(),
        outcome: VirtualDisplayModeOutcome::Failed("driver pipe IO failed".to_string()),
    };
    let model = build_virtual_display_response(payload, None).expect("build error model");
    assert_eq!(model.request_id, "req-43");
    assert_eq!(
        model.signaling_type as i32,
        SignalingType::DisplaySettingsChanged as i32
    );
    assert_eq!(model.to_connection_id.as_deref(), Some("conn-8"));
    let state = model.response_state.expect("error response carries state");
    assert_eq!(state.error_code, DeskErrorCode::INVALID_STATE.code());
    assert_eq!(state.message.as_deref(), Some("driver pipe IO failed"));
}

/// Applied response must update the supervisor's full mode cache.
/// The cache feeds two paths:
///   * `refresh_hz=0` fallback in the auto-resolution router path
///   * the same-resolution idempotent short-circuit in the router
///
/// Without this update the daemon would never learn the driver's
/// actual mode and could neither fill in refresh nor skip redundant
/// IPC.
#[test]
fn build_virtual_display_response_applied_updates_supervisor_cache() {
    use crate::daemon::pc_manager::PcRegistry;
    use crate::daemon::virtual_display::VirtualDisplaySupervisor;
    use crate::daemon::worker_manager::WorkerManager;
    use crate::model::settings::{Settings, SharedSettings};
    use actix_web::web;
    let shared = SharedSettings::from(Settings::default());
    let settings = web::Data::new(shared);
    let pc_registry = PcRegistry::new();
    let (worker_mgr, _rx) = WorkerManager::new(settings, pc_registry);
    let supervisor =
        std::sync::Arc::new(VirtualDisplaySupervisor::new_disabled_for_test(worker_mgr));
    // Pre-condition: cache is empty (no observation yet).
    assert_eq!(supervisor.last_refresh_hz(), 0);
    assert!(supervisor.last_known_mode().is_none());

    let payload = VirtualDisplayModeResponsePayload {
        connection_epoch: "epoch".to_string(),
        request_id: "req-cache".to_string(),
        connection_id: "conn-cache".to_string(),
        outcome: VirtualDisplayModeOutcome::Applied(VirtualDisplayModeData {
            width: 1920,
            height: 1080,
            refresh_hz: 144,
        }),
    };
    let _model =
        build_virtual_display_response(payload, Some(&supervisor)).expect("build success model");
    assert_eq!(
        supervisor.last_known_mode(),
        Some((1920, 1080, 144)),
        "Applied outcome must update the full supervisor cache (W,H,Hz)",
    );
    assert_eq!(
        supervisor.last_refresh_hz(),
        144,
        "refresh accessor must stay consistent with the new full-mode cache",
    );
}

/// Regression: an Applied response with a zero dimension is treated
/// as a malformed echo and must not poison the cache. Guards against
/// a future driver bug that reports `width=0` on a transient race.
#[test]
fn build_virtual_display_response_applied_zero_dimension_is_ignored() {
    use crate::daemon::pc_manager::PcRegistry;
    use crate::daemon::virtual_display::VirtualDisplaySupervisor;
    use crate::daemon::worker_manager::WorkerManager;
    use crate::model::settings::{Settings, SharedSettings};
    use actix_web::web;
    let shared = SharedSettings::from(Settings::default());
    let settings = web::Data::new(shared);
    let pc_registry = PcRegistry::new();
    let (worker_mgr, _rx) = WorkerManager::new(settings, pc_registry);
    let supervisor =
        std::sync::Arc::new(VirtualDisplaySupervisor::new_disabled_for_test(worker_mgr));
    // Pre-seed a fully-formed mode so the test can detect overwrite.
    supervisor.record_applied_mode(1920, 1080, 60);

    let payload = VirtualDisplayModeResponsePayload {
        connection_epoch: "epoch".to_string(),
        request_id: "req-zero".to_string(),
        connection_id: "conn-zero".to_string(),
        outcome: VirtualDisplayModeOutcome::Applied(VirtualDisplayModeData {
            width: 0,
            height: 1080,
            refresh_hz: 60,
        }),
    };
    let _model =
        build_virtual_display_response(payload, Some(&supervisor)).expect("build success model");
    assert_eq!(
        supervisor.last_known_mode(),
        Some((1920, 1080, 60)),
        "zero-dimension Applied must be ignored — pre-seeded cache stays",
    );
}

/// Failed response must NOT update the cache — the driver did not
/// apply anything so there is no mode to remember. Guards against a
/// future refactor that records unconditionally and poisons the
/// cache with a stale value after a transient driver failure.
#[test]
fn build_virtual_display_response_failed_does_not_update_supervisor_cache() {
    use crate::daemon::pc_manager::PcRegistry;
    use crate::daemon::virtual_display::VirtualDisplaySupervisor;
    use crate::daemon::worker_manager::WorkerManager;
    use crate::model::settings::{Settings, SharedSettings};
    use actix_web::web;
    let shared = SharedSettings::from(Settings::default());
    let settings = web::Data::new(shared);
    let pc_registry = PcRegistry::new();
    let (worker_mgr, _rx) = WorkerManager::new(settings, pc_registry);
    let supervisor =
        std::sync::Arc::new(VirtualDisplaySupervisor::new_disabled_for_test(worker_mgr));
    // Pre-seed a fully-formed mode so the test can detect overwrites.
    supervisor.record_applied_mode(1280, 720, 120);

    let payload = VirtualDisplayModeResponsePayload {
        connection_epoch: "epoch".to_string(),
        request_id: "req-fail".to_string(),
        connection_id: "conn-fail".to_string(),
        outcome: VirtualDisplayModeOutcome::Failed("driver pipe IO failed".to_string()),
    };
    let _model =
        build_virtual_display_response(payload, Some(&supervisor)).expect("build error model");
    assert_eq!(
        supervisor.last_known_mode(),
        Some((1280, 720, 120)),
        "Failed outcome must not touch supervisor cache",
    );
}

/// Non-service-daemon startup paths leave `RouterContext.virtual_display`
/// at `None`. If a stale or test-induced `VirtualDisplayAttachResult`
/// arrives, the dispatch helper must drop it without panicking.
/// Regression guard for the disabled-supervisor branch.
#[tokio::test]
async fn dispatch_attach_result_drops_message_when_supervisor_disabled() {
    use desk_ipc_protocol::message::{
        VirtualDisplayAttachOutcome, VirtualDisplayAttachResultPayload,
    };
    let payload = VirtualDisplayAttachResultPayload {
        instance_id: "SWD\\LcxboxVirtualDisplay\\LcxboxVirtualDisplay".to_string(),
        outcome: VirtualDisplayAttachOutcome::Attached(r"\\.\DISPLAY4".to_string()),
    };
    // No panic, no error — just a warn-and-drop side effect.
    dispatch_attach_result(payload, None).await;
}

// ====== AI agent response routing ======

/// The daemon rebuilds an outbound `SignalingType::AgentCapabilityCompleted`
/// model carrying the `AgentOutcome` verbatim for both the `Ok`
/// (output) and `Err` (capability-level error) arms. The
/// transport-level `response_state` is always success — the business
/// error lives inside the `AgentOutcome::Err` so the control end gets
/// the full structured `AgentError`.
#[test]
fn agent_capability_completed_outbound_rebuild_both_arms() {
    use desk_agent_protocol::{
        AgentError, AgentErrorKind, AgentOutcome, ContainerListOutput, OperationOutput,
        ReadContextOutput,
    };

    for (request_id, conn, outcome) in [
        (
            "req-ok",
            Some("conn-1".to_string()),
            AgentOutcome::Ok(OperationOutput::ReadContext(
                ReadContextOutput::ContainerList(ContainerListOutput {
                    containers: vec![],
                    truncated: false,
                }),
            )),
        ),
        (
            "req-err",
            Some("conn-1".into()),
            AgentOutcome::Err(AgentError {
                kind: AgentErrorKind::PermissionDenied,
                message: "capability not granted".to_string(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            }),
        ),
    ] {
        let tx = Arc::new(crate::daemon::upstreams::Upstreams::default());
        let mut rx = crate::daemon::upstreams::TestUpstream::new(&tx, "test-center");
        if let Some(id) = &conn {
            tx.claim(id, "test-center");
        }
        send_browser_response(
            &tx,
            "AgentCapabilityCompleted",
            request_id,
            &conn,
            SignalingType::AgentCapabilityCompleted,
            Some(&outcome),
        );
        let text = rx.try_recv().expect("browser received its response");
        let model: SignalingModel = serde_json::from_str(&text).unwrap();
        assert_eq!(model.request_id, request_id);
        assert_eq!(
            model.signaling_type as i32,
            SignalingType::AgentCapabilityCompleted as i32
        );
        assert_eq!(model.to_connection_id, conn);
        // Transport state is success regardless of the business result.
        assert_eq!(model.response_state.as_ref().unwrap().error_code, 0);
        // The AgentOutcome round-trips out of signaling_data.
        let decoded = model.get_data::<AgentOutcome>().expect("outcome data");
        assert_eq!(decoded, outcome);
    }
}

#[test]
fn resident_worker_readiness_reaches_the_central_without_a_bound_connection() {
    use desk_ipc_protocol::message::{ComputerUseReadinessPayload, WorkerToService};
    let readiness = crate::worker::agent::computer_use_broker::ComputerUseBroker::new().readiness(
        &crate::model::settings::ComputerUseSettings::default(),
        false,
        false,
    );
    let message =
        WorkerToService::ComputerUseReadinessUpdated(ComputerUseReadinessPayload { readiness });
    assert_eq!(message.connection_id(), None);
    assert!(resident_global_control(&message));
}

#[test]
fn a_resident_worker_wayland_portal_state_reaches_the_daemon_without_a_bound_connection() {
    use desk_ipc_protocol::message::{WaylandPortalStatusPayload, WorkerToService};
    let message = WorkerToService::WaylandPortalStatus(WaylandPortalStatusPayload {
        snapshot: desk_wayland_portal::PortalSnapshot::not_configured(
            desk_wayland_portal::PortalAvailability::default(),
        ),
    });
    assert_eq!(message.connection_id(), None);
    assert!(resident_global_control(&message));
}

#[test]
fn a_resident_worker_answer_to_a_label_revocation_is_not_dropped() {
    use desk_ipc_protocol::message::{RevokeExecSandboxLabelsReply, WorkerToService};
    let message = WorkerToService::ExecSandboxLabelsRevoked(RevokeExecSandboxLabelsReply {
        request_id: "r".to_string(),
        revoked: 1,
        in_use: 0,
        error: None,
    });
    assert_eq!(message.connection_id(), None);
    assert!(resident_global_control(&message));
}

/// A stamped `RequestRemoteAccess` or `StartTerminal` produced the way a signal
/// central produces it (the shared facade wrapper) reaches the router through the
/// full inbound path on links other than the manager link — the remote-signaling
/// link and the ServiceDaemon loopback — while unstamped copies are dropped
/// before it. Reaching the router is observed as its reply carrying the frame's
/// request id; the admission each stamp yields is covered by the router tests.
#[tokio::test]
async fn stamped_admission_frames_reach_the_router_on_every_configured_link() {
    use crate::daemon::pc_manager::AdmissionOrigin;
    use desk_signal_facade::model::request_remote_authz::AuthorizedTerminalStart;

    for origin in [AdmissionOrigin::RemoteSignal, AdmissionOrigin::Local] {
        let (mut ctx, mut out_rx) = make_router_ctx().await;
        ctx.admission_origin = origin.clone();
        let audience = ctx
            .settings
            .write()
            .await
            .system
            .get_or_generate_client_id();
        let stamp = |request_id: &str, ceiling: Option<SecuritySettings>| RequestRemoteAuthz {
            version: REQUEST_REMOTE_AUTHZ_VERSION,
            access_ceiling: ceiling,
            grant_session_id: None,
            generation: 0,
            actor: desk_signal_facade::model::request_remote_authz::ActorSummary::unknown(),
            request_id: request_id.to_string(),
            audience: audience.clone(),
            expires_at: Some("2999-01-01T00:00:00Z".to_string()),
        };
        let frame = |request_id: &str, kind: SignalingType, data: serde_json::Value| {
            serde_json::to_string(&SignalingModel::new(
                request_id,
                kind,
                Some(format!("{request_id}-conn")),
                None,
                Some(data),
                None,
            ))
            .unwrap()
        };
        let mut replied = |request_id: &str| {
            let mut seen = false;
            while let Ok(text) = out_rx.try_recv() {
                let reply: SignalingModel = serde_json::from_str(&text).unwrap();
                seen |= reply.request_id == request_id;
            }
            seen
        };
        let remote_inner = serde_json::to_value(RequestRemoteModel::default()).unwrap();
        let ceiling = SecuritySettings {
            allow_terminal: Some(true),
            ..SecuritySettings::default()
        };

        for (request_id, stamp_ceiling) in [("owner-req", None), ("code-req", Some(ceiling))] {
            let wrapped = AuthorizedRequestRemote {
                inner: remote_inner.clone(),
                authz: stamp(request_id, stamp_ceiling),
            };
            handle_inbound_signaling_text(
                frame(
                    request_id,
                    SignalingType::RequestRemoteAccess,
                    serde_json::to_value(&wrapped).unwrap(),
                ),
                &ctx,
            )
            .await;
            assert!(replied(request_id), "{request_id} on {origin:?}");
        }

        handle_inbound_signaling_text(
            frame(
                "bare-req",
                SignalingType::RequestRemoteAccess,
                remote_inner.clone(),
            ),
            &ctx,
        )
        .await;
        assert!(!replied("bare-req"), "bare request on {origin:?}");

        let terminal = AuthorizedTerminalStart {
            inner: serde_json::to_value(start_terminal_session()).unwrap(),
            authz: stamp("term-req", None),
        };
        handle_inbound_signaling_text(
            frame(
                "term-req",
                SignalingType::StartTerminal,
                serde_json::to_value(&terminal).unwrap(),
            ),
            &ctx,
        )
        .await;
        assert!(replied("term-req"), "terminal on {origin:?}");

        handle_inbound_signaling_text(
            frame(
                "bare-term",
                SignalingType::StartTerminal,
                serde_json::to_value(start_terminal_session()).unwrap(),
            ),
            &ctx,
        )
        .await;
        assert!(!replied("bare-term"), "bare terminal on {origin:?}");
    }
}

#[test]
fn a_physical_mode_restore_without_a_connection_is_not_forwarded() {
    use desk_ipc_protocol::message::{
        PhysicalDisplayModeOutcome, PhysicalDisplayModeResponsePayload,
    };
    let payload = |connection_id: &str| PhysicalDisplayModeResponsePayload {
        request_id: "req".into(),
        connection_id: connection_id.into(),
        connection_epoch: "epoch".into(),
        operation_id: 1,
        outcome: PhysicalDisplayModeOutcome::Failed("no".into()),
    };
    assert!(build_physical_display_response(payload("")).is_none());
    let model = build_physical_display_response(payload("conn-1"))
        .expect("a reply with a connection is forwarded")
        .expect("model");
    assert_eq!(model.to_connection_id.as_deref(), Some("conn-1"));
    assert_eq!(
        model.signaling_type as i32,
        SignalingType::DisplaySettingsChanged as i32
    );
}

fn addr(text: &str) -> std::net::SocketAddr {
    text.parse().unwrap()
}

/// The registration a connection reports follows the address it dialed and
/// the scheme; only the private-plaintext case depends on the switch.
#[test]
fn registration_declares_secrets_for_the_dialed_address() {
    let mut settings = Settings::default();
    let declared = |settings: &Settings, ip: &str, tls: bool| {
        connection_loop::RegistrationMetadata::current(settings, ip.parse().unwrap(), tls)
            .receives_secrets
    };
    for allow in [false, true] {
        settings.ai_policy.allow_secrets_over_lan_plain_ws = allow;
        assert!(declared(&settings, "203.0.113.7", true));
        assert!(declared(&settings, "127.0.0.1", false));
        assert!(declared(&settings, "::1", false));
        assert_eq!(declared(&settings, "192.168.1.10", false), allow);
        assert_eq!(declared(&settings, "fd00:1::5", false), allow);
        assert!(!declared(&settings, "203.0.113.7", false));
        assert!(!declared(&settings, "169.254.10.1", false));
        assert!(!declared(&settings, "fe80::1", false));
        assert!(!declared(&settings, "169.254.169.254", true));
    }

    // Flipping the switch moves the registration of a private plaintext
    // connection, which then reconnects; an encrypted one is unaffected.
    let off = Settings::default();
    let mut on = Settings::default();
    on.ai_policy.allow_secrets_over_lan_plain_ws = true;
    let lan: std::net::IpAddr = "10.0.0.8".parse().unwrap();
    assert_ne!(
        connection_loop::RegistrationMetadata::current(&off, lan, false),
        connection_loop::RegistrationMetadata::current(&on, lan, false)
    );
    assert_eq!(
        connection_loop::RegistrationMetadata::current(&off, lan, true),
        connection_loop::RegistrationMetadata::current(&on, lan, true)
    );
}

/// A host name resolving to several addresses: each attempt registers the
/// declaration of the one address it dials, recomputed on fallback.
#[actix_web::test]
async fn each_dial_attempt_declares_for_its_own_address() {
    let mut settings = Settings::default();
    settings.ai_policy.allow_secrets_over_lan_plain_ws = true;
    let settings = SharedSettings::from(settings);
    let candidates = [
        addr("192.168.1.10:80"),
        addr("203.0.113.7:80"),
        addr("10.0.0.8:80"),
    ];
    let mut attempts = Vec::new();
    let dialed = connection_loop::dial_first_candidate(
        &settings,
        &candidates,
        false,
        |addr, registration| {
            attempts.push((addr, registration.receives_secrets));
            let reachable = addr == candidates[2];
            async move {
                if reachable {
                    Ok("connected")
                } else {
                    Err("refused".to_string())
                }
            }
        },
    )
    .await
    .expect("the third candidate connects");
    assert_eq!(
        attempts,
        [
            (candidates[0], true),
            (candidates[1], false),
            (candidates[2], true)
        ]
    );
    assert_eq!(dialed.0, "connected");
    assert_eq!(dialed.1, candidates[2]);
    assert!(dialed.2.receives_secrets);

    let none = connection_loop::dial_first_candidate(&settings, &candidates, false, |_, _| async {
        Err::<(), _>("refused".to_string())
    })
    .await;
    assert!(none.is_none());
}

#[test]
fn the_dial_target_keeps_the_host_and_default_ports() {
    assert_eq!(
        connection_loop::dial_host_and_port("wss://signal.example/api/desk/signaling").unwrap(),
        ("signal.example".to_string(), 443)
    );
    assert_eq!(
        connection_loop::dial_host_and_port("ws://[::1]:5174/api").unwrap(),
        ("[::1]".to_string(), 5174)
    );
    assert_eq!(
        connection_loop::dial_host_and_port("ws://10.0.0.8/x").unwrap(),
        ("10.0.0.8".to_string(), 80)
    );
}

/// A saved AI policy wakes the registration check at once, long before the
/// periodic tick would.
#[actix_web::test]
async fn a_saved_ai_policy_rechecks_the_registration_without_the_timer() {
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(SharedSettings::from(Settings::for_test_config(
        &dir.path().join("config"),
    )));
    let coordinator =
        crate::model::settings_coordinator::SettingsCoordinator::from_settings(shared).await;
    let mut changes = coordinator.subscribe_ai_policy();
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    // The interval's first tick is immediate; the next is an hour away.
    tick.tick().await;
    let recheck = connection_loop::registration_recheck(&mut tick, &mut changes);
    tokio::pin!(recheck);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut recheck)
            .await
            .is_err(),
        "nothing changed yet"
    );
    coordinator
        .commit(|settings| {
            settings.ai_policy.allow_secrets_over_lan_plain_ws = true;
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), recheck)
        .await
        .expect("the save wakes the check");
}

#[tokio::test]
async fn client_version_126_127_and_from_connection_spoofing_defense() {
    let (router_ctx, _out_tx) = make_router_ctx().await;
    let manager_ctx = manager_link_ctx(&router_ctx).await;
    let remote_ctx = RouterContext {
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::RemoteSignal,
        ..router_ctx.clone()
    };

    let err_126 = error_frame(DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code(), "upgrade");
    let err_127 = error_frame(DeskErrorCode::CLIENT_VERSION_REJECTED.code(), "policy");

    // 126 stops both Manager and RemoteSignal, never Local.
    assert_eq!(
        handle_inbound_signaling_text(err_126.clone(), &manager_ctx).await,
        InboundOutcome::FatalReject {
            error_code: DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code(),
            message: "upgrade".into(),
        }
    );
    assert_eq!(
        handle_inbound_signaling_text(err_126.clone(), &remote_ctx).await,
        InboundOutcome::FatalReject {
            error_code: DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code(),
            message: "upgrade".into(),
        }
    );
    assert_eq!(
        handle_inbound_signaling_text(err_126, &router_ctx).await,
        InboundOutcome::Continue
    );

    // 127 stops Manager only, never RemoteSignal or Local.
    assert_eq!(
        handle_inbound_signaling_text(err_127.clone(), &manager_ctx).await,
        InboundOutcome::FatalReject {
            error_code: DeskErrorCode::CLIENT_VERSION_REJECTED.code(),
            message: "policy".into(),
        }
    );
    assert_eq!(
        handle_inbound_signaling_text(err_127.clone(), &remote_ctx).await,
        InboundOutcome::Continue
    );
    assert_eq!(
        handle_inbound_signaling_text(err_127, &router_ctx).await,
        InboundOutcome::Continue
    );

    // Peer-spoofed Error(126/127) carrying `from_connection_id` is rejected on both trusted links.
    for code in [
        DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code(),
        DeskErrorCode::CLIENT_VERSION_REJECTED.code(),
    ] {
        let spoofed = serde_json::to_string(
            &SignalingModel::error(
                "spoof",
                SignalingType::Error,
                Some("peer-1".into()),
                None,
                DeskErrorCode::from_wire(code),
                "spoofed",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            handle_inbound_signaling_text(spoofed.clone(), &manager_ctx).await,
            InboundOutcome::Continue
        );
        assert_eq!(
            handle_inbound_signaling_text(spoofed, &remote_ctx).await,
            InboundOutcome::Continue
        );
    }
}

#[actix_web::test]
async fn remote_signaling_link_status_and_retry_endpoints_stay_isolated_from_manager_link() {
    use actix_web::{App, test};
    let manager_state = Arc::new(ManagerLinkState::new());
    let remote_state = Arc::new(RemoteSignalingLinkState::new());
    remote_state
        .record_fatal(126, "oss client upgrade".into())
        .await;

    let app = test::init_service(
        App::new()
            .app_data(web::Data::new(manager_state.clone()))
            .app_data(web::Data::new(remote_state.clone()))
            .service(crate::controller::manager_link::query_manager_link_status)
            .service(crate::controller::manager_link::query_remote_signaling_link_status)
            .service(crate::controller::manager_link::retry_remote_signaling_link),
    )
    .await;

    let mgr_resp: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::get()
            .uri("/manager-link/status")
            .to_request(),
    )
    .await;
    assert_eq!(mgr_resp["data"]["blocked"], false);

    let rem_resp: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::get()
            .uri("/remote-signaling-link/status")
            .to_request(),
    )
    .await;
    assert_eq!(rem_resp["data"]["blocked"], true);
    assert_eq!(rem_resp["data"]["error_code"], 126);

    let waiter = {
        let remote_state = remote_state.clone();
        actix_web::rt::spawn(async move { remote_state.await_retry().await })
    };
    tokio::task::yield_now().await;
    let retry_resp: serde_json::Value = test::call_and_read_body_json(
        &app,
        test::TestRequest::post()
            .uri("/remote-signaling-link/retry")
            .to_request(),
    )
    .await;
    assert_eq!(retry_resp["data"], true);
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
}
