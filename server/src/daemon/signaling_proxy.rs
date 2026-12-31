use super::manager_link_gate::ManagerLinkGate;
use super::manager_link_state::ManagerLinkState;
use super::pc_manager::PcRegistry;
use super::remote_signaling_link_state::RemoteSignalingLinkState;
use super::signaling_router::{self, RouterContext};
use super::support_link_state::SupportLinkState;
use super::virtual_display::VirtualDisplaySupervisor;
use super::worker_manager::{WorkerManager, WorkerMessageReceiver};
use crate::agent_adapter::redaction::RegexRedactor;
use crate::host_control::HostControlHub;
use crate::model::settings::{SharedSettings, StartupMode};
use crate::worker::agent::LocalDeviceAgent;
use crate::worker::agent::audit_sink::{LogAuditSink, RemoteAuditSink};
use actix_web::web;
use awc::{Client, Connector};
use desk_agent_protocol::audit::AuditSink;
use desk_agent_protocol::authz::{AuthorizationBlock, AuthorizedControlPayload};
use desk_agent_protocol::exec_lifecycle::{ExecLifecycleEvent, ExecLifecyclePayload};
use desk_ipc_protocol::message::{
    ERROR_CODE_MEDIA_TRANSPORT_STUCK, MediaKind, MediaSettingsAppliedPayload,
    MediaSettingsApplyOutcome, PhysicalDisplayModeOutcome, VirtualDisplayModeOutcome,
    WorkerToService,
};
use desk_signal_facade::model::{
    remote_session::{SystemAudioCaptureState, SystemAudioCaptureStateData},
    request_remote_authz::{AuthorizedRequestRemote, AuthorizedTerminalStart, RequestRemoteAuthz},
    signal::{RemoteDeskTypeEnum, SignalingModel, SignalingResponseState, SignalingType},
    version::VersionInfo,
    virtual_display::{ChangeDisplaySettingsPayload, PhysicalDisplayChangedData},
};
use desk_utils::error::DeskErrorCode;
use futures_util::{SinkExt, StreamExt};
use log::{debug, error, info, warn};
use std::{sync::Arc, time::Duration};
use tokio::sync::{broadcast, watch};

/// The connection owed a command's progress and result. A daemon-run root
/// PTY has no worker whose retirement could settle it.
#[derive(Clone)]
pub struct EdgeExecRoute {
    pub connection: tokio::sync::mpsc::UnboundedSender<String>,
    pub worker: Option<super::worker_manager::RetiredWorker>,
}

pub type EdgeExecPending = std::sync::Mutex<std::collections::HashMap<String, EdgeExecRoute>>;

pub(crate) fn take_edge_exec_correlation(
    pending: &EdgeExecPending,
    request_id: &str,
) -> Option<EdgeExecRoute> {
    pending.lock().unwrap().remove(request_id)
}

/// The next worker instance taken out of service; never resolves without a
/// receiver, which only a second proxy on the same manager lacks.
async fn next_retired_worker(
    receiver: &mut Option<super::worker_manager::RetiredWorkerReceiver>,
) -> Option<super::worker_manager::RetiredWorker> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) fn typed_signaling_text<T: serde::Serialize>(
    request_id: &str,
    signaling_type: SignalingType,
    to_connection_id: Option<String>,
    payload: &T,
) -> Option<String> {
    let value = match serde_json::to_value(payload) {
        Ok(value) => value,
        Err(error) => {
            warn!("[SignalingProxy] Failed to serialise {signaling_type:?} payload: {error}");
            return None;
        }
    };
    let frame = SignalingModel::new(
        request_id,
        signaling_type,
        None,
        to_connection_id,
        Some(value),
        None,
    );
    serde_json::to_string(&frame)
        .inspect_err(|error| {
            warn!("[SignalingProxy] Failed to serialise {signaling_type:?} frame: {error}");
        })
        .ok()
}

fn audio_phase_is_authorized(
    expected_terminal: Option<desk_ipc_protocol::message::AudioPipelinePhase>,
    desired_active: bool,
    phase: desk_ipc_protocol::message::AudioPipelinePhase,
) -> bool {
    if phase == desk_ipc_protocol::message::AudioPipelinePhase::Active && !desired_active {
        return false;
    }
    expected_terminal != Some(desk_ipc_protocol::message::AudioPipelinePhase::Off)
        || matches!(
            phase,
            desk_ipc_protocol::message::AudioPipelinePhase::Off
                | desk_ipc_protocol::message::AudioPipelinePhase::Failed
        )
}

fn reject_media_settings_command(
    coordinator: &mut crate::daemon::pc_manager::PerConnectionMediaCoordinator,
    payload: &MediaSettingsAppliedPayload,
) -> bool {
    if payload.outcome == MediaSettingsApplyOutcome::Accepted
        || payload
            .source_request_id
            .as_deref()
            .is_some_and(|request_id| {
                coordinator.current_apply_request_id.as_deref() != Some(request_id)
            })
    {
        return false;
    }
    match payload.media_kind {
        MediaKind::Video if coordinator.video.generation == payload.generation => {
            coordinator.video.lifecycle = crate::daemon::pc_manager::MediaSlotLifecycle::Stable;
            coordinator.video.pending_generation = None;
            if coordinator
                .video_terminal_waiter
                .as_ref()
                .is_some_and(|(generation, _)| *generation == payload.generation)
                && let Some((_, waiter)) = coordinator.video_terminal_waiter.take()
            {
                let _ = waiter.send(Err(payload.outcome));
            }
            true
        }
        MediaKind::Audio if coordinator.audio.generation == payload.generation => {
            coordinator.audio.lifecycle = crate::daemon::pc_manager::MediaSlotLifecycle::Stable;
            coordinator.audio.pending_generation = None;
            coordinator.audio_expected_terminal = None;
            coordinator.audio_desired_active = false;
            if coordinator
                .audio_terminal_waiter
                .as_ref()
                .is_some_and(|(generation, _)| *generation == payload.generation)
                && let Some((_, waiter)) = coordinator.audio_terminal_waiter.take()
            {
                let _ = waiter.send(Err(payload.outcome));
            }
            true
        }
        _ => false,
    }
}

/// Whether the host should keep the manager link connected right now: the
/// manager URL and API token are both configured (non-empty) **and** the
/// host-local `manager_enabled` toggle is not turned off (`Some(false)`).
///
/// The single predicate behind the always-on manager upstream guard, the
/// on-demand support-code guard, and the shared [`ManagerLinkGate`] value, so
/// none of them can drift from the others.
pub fn manager_link_should_connect(
    manager_url: &Option<String>,
    manager_api_token: &Option<String>,
    manager_enabled: Option<bool>,
) -> bool {
    let url_ok = manager_url.as_ref().map(|u| !u.is_empty()).unwrap_or(false);
    let token_ok = manager_api_token
        .as_ref()
        .map(|t| !t.is_empty())
        .unwrap_or(false);
    url_ok && token_ok && manager_enabled != Some(false)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_signaling_proxy(
    settings: web::Data<SharedSettings>,
    settings_coordinator: Arc<crate::model::settings_coordinator::SettingsCoordinator>,
    worker_mgr: WorkerManager,
    host_control_hub: Arc<HostControlHub>,
    mut worker_rx: WorkerMessageReceiver,
    pc_registry: PcRegistry,
    virtual_display: Option<Arc<VirtualDisplaySupervisor>>,
    // Shared host→manager link status: records a fatal registration rejection and
    // carries the manual-retry signal. The same handle is exposed to the host REST
    // API so the UI can show the rejection and trigger a reconnect.
    manager_link_state: Arc<ManagerLinkState>,
    remote_signaling_link_state: Arc<RemoteSignalingLinkState>,
    // On-demand temporary-support lifecycle: the host REST API flips it active to
    // request a support code on the regular Server upstream. The same handle
    // rides into the router context so the
    // inbound `SupportCodeIssued` handler can record the code + arm its TTL.
    support_link_state: Arc<SupportLinkState>,
    // Shared "should the manager link be connected" gate. Flipping it to `false`
    // (host UI disabling the manager connection) tears the current manager /
    // link down and puts the remote audit sink back to purely-local.
    manager_link_gate: Arc<ManagerLinkGate>,
    inprocess_computer_use_broker: Option<
        Arc<crate::worker::agent::computer_use_broker::ComputerUseBroker>,
    >,
    // This host's durable exec ledger. Opened by the daemon entry point, which is
    // common to all three host forms, so every dispatch path has one.
    exec_ledger: Arc<crate::daemon::exec_ledger::ExecLedger>,
) -> Result<(), Box<dyn std::error::Error>> {
    info!("Signaling proxy starting");
    #[cfg(target_os = "linux")]
    if settings.read().await.args.startup_mode == StartupMode::ServiceDaemon {
        match crate::daemon::linux_exec_pty::initialize_runtime().await {
            Ok(_) => info!("[exec-pty] root systemd containment is ready"),
            Err(error) => warn!("[exec-pty] interactive elevation remains unavailable: {error}"),
        }
    }
    let exec_pty_carriers =
        Arc::new(crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry::new());

    let upstreams = pc_registry.upstreams.clone();
    let credential_scopes =
        crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry::default();
    pc_registry.set_manager_credential_scopes(credential_scopes.clone());

    // Operator command templates (built-in baseline ∪ manager-synced) are shared by
    // every inbound execution path so preview and dispatch see the same snapshot.
    let command_templates = Arc::new(crate::daemon::command_templates::CommandTemplateCache::new());
    let command_blocklist =
        Arc::new(crate::daemon::command_blocklist::CommandBlocklistCache::new());
    // Default / DeskServer read in this process; a ServiceDaemon has the session
    // user's worker read.
    let remote_read = match settings.read().await.args.startup_mode {
        StartupMode::ServiceDaemon => Some(signaling_router::RemoteReadExecutor::SessionWorker),
        _ => {
            let audit: Arc<dyn AuditSink> = Arc::new(LogAuditSink);
            let agent = Arc::new(match inprocess_computer_use_broker.clone() {
                Some(broker) => LocalDeviceAgent::with_settings_and_broker(
                    settings.clone().into_inner(),
                    broker,
                )
                .with_audit(audit),
                None => {
                    LocalDeviceAgent::with_settings(settings.clone().into_inner()).with_audit(audit)
                }
            });
            // Serves a central read-tool call against the same in-process
            // agent, redacting fail-closed.
            let edge_read = Arc::new(crate::agent_adapter::remote_read::EdgeReadInvoker::new(
                agent,
                Arc::new(RegexRedactor::new()),
                settings.clone().into_inner(),
            ));
            Some(signaling_router::RemoteReadExecutor::InProcess(edge_read))
        }
    };

    // The audit sink always logs locally and best-effort reports each event to
    // the manager (DB persistence) over the outbound lane. Whether the manager
    // report is emitted is decided dynamically at record time from the shared
    // [`ManagerLinkGate`]: when the manager link should not be connected (unset /
    // disabled at runtime) the sink stays purely local, so the choice is never a
    // stale startup decision. When no manager upstream is live the frame is
    // dropped and the local log retains the event.
    let audit_sink: Arc<dyn AuditSink> = Arc::new(RemoteAuditSink::new(
        upstreams.clone(),
        manager_link_gate.clone(),
    ));

    // The daemon constructs `pc_registry` once in `daemon::mod` and shares
    // it with both `WorkerManager` (for the media-pipe receiver) and the
    // signaling proxy (for inbound SDP/ICE handlers). Using a single
    // registry across all signaling endpoints (local / remote signaling /
    // remote manager) means the same PC handles inbound messages
    // regardless of which WS surfaced them.
    let router_ctx = RouterContext {
        exec_ledger: exec_ledger.clone(),
        exec_capacity: Arc::new(crate::daemon::exec_capacity::ExecCapacity::new()),
        exec_output_reads: Default::default(),
        upstreams: upstreams.clone(),
        connection_tx: None,
        pc_registry: pc_registry.clone(),
        admission_origin: crate::daemon::pc_manager::AdmissionOrigin::Local,
        peer_server_api_version: None,
        file_recovery_authority: None,
        manager_credential_link: None,
        exec_pty_link: None,
        receives_secrets: false,
        settings: settings.clone(),
        settings_coordinator: Arc::clone(&settings_coordinator),
        policy: crate::model::policy_access::PolicyAccess::authoritative(Arc::clone(
            &settings_coordinator,
        )),
        host_control_hub: host_control_hub.clone(),
        worker_mgr: worker_mgr.clone(),
        // Some(...) only in service-daemon mode; in-process and
        // desk-server modes leave this None so the router replies
        // with FEATURE_UNAVAILABLE for every inbound
        // ChangeDisplaySettings.
        virtual_display: virtual_display.clone(),
        physical_display: Arc::new(
            crate::daemon::physical_display::PhysicalDisplaySupervisor::new(),
        ),
        remote_read: remote_read.clone(),
        // Confirmed execution is available wherever an in-process worker can
        // execute (Default / DeskServer), using the same in-process availability.
        exec_supported: matches!(
            remote_read,
            Some(signaling_router::RemoteReadExecutor::InProcess(_))
        ),
        exec_approvals: Arc::new(crate::daemon::exec_approval::PendingApprovalStore::new()),
        command_templates: command_templates.clone(),
        command_blocklist: command_blocklist.clone(),
        // Audit sink: when a manager is configured, report events to the
        // manager for DB persistence; otherwise keep the local log sink.
        audit: audit_sink.clone(),
        // Per-call central authorization is injected by the inbound
        // dispatcher; the shared base context carries none.
        inbound_authz: None,
        inbound_request_remote_authz: None,
        inbound_start_terminal_authz: None,
        // Edge exec correlation set, shared with the worker-message loop below so
        // a worker `ExecutionCompleted` for an in-flight edge attempt is relayed to
        // the central host as a `EdgeExecResult`.
        edge_exec_pending: Default::default(),
        // On-demand temporary-support lifecycle, shared with the support loop.
        support_link_state: support_link_state.clone(),
    };
    pc_registry.set_physical_display_supervisor(router_ctx.physical_display.clone());
    // A commit that turns AI commands off stops background slots in place.
    settings_coordinator.bind_exec_capacity(Arc::clone(&router_ctx.exec_capacity));

    let credential_expiry_handle = {
        let mut expiry_rx = credential_scopes.subscribe_expirations();
        let router_ctx = router_ctx.clone();
        actix_web::rt::spawn(async move {
            loop {
                match expiry_rx.recv().await {
                    Ok(expiry) => {
                        teardown_manager_members(
                            &router_ctx,
                            &expiry.members,
                            "manager-credential-proof-expired",
                        )
                        .await;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        error!(
                            "[credential-proof] expiry consumer lagged by {skipped} events; \
                             credential teardown capacity is insufficient"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    };

    let local_handle = {
        let settings = settings.clone();
        let router_ctx = router_ctx.clone();
        let credential_scopes = credential_scopes.clone();
        let exec_pty_carriers = Arc::clone(&exec_pty_carriers);
        actix_web::rt::spawn(async move {
            loop {
                let (port, enable_ipv6, listen_v4, listen_v6, local_token, startup_mode) = {
                    let s = settings.read().await;
                    (
                        s.system.port,
                        s.system.enable_ipv6,
                        s.system.listen_addr_ipv4.clone(),
                        s.system.listen_addr_ipv6.clone(),
                        s.system.local_signaling_token.clone().unwrap_or_default(),
                        s.args.startup_mode.clone(),
                    )
                };

                // In Default mode connect to the embedded server port; in
                // ServiceDaemon mode connect to the daemon's own HTTP server.
                // All other modes have no local signaling endpoint.
                let effective_port = match startup_mode {
                    StartupMode::Default => port,
                    StartupMode::ServiceDaemon => crate::daemon::local_api::SERVICE_API_PORT,
                    _ => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        continue;
                    }
                };

                if local_token.is_empty() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }

                // Derive the local connect host from the same listener plan as
                // the HTTP server so loopback-hardened or IPv6-only configs match.
                let local_url = if startup_mode == StartupMode::ServiceDaemon {
                    format!("ws://127.0.0.1:{effective_port}/api/desk/signaling")
                } else {
                    match desk_utils::network::resolve_listen_plan(
                        enable_ipv6,
                        desk_utils::network::check_ipv6_available(),
                        &listen_v4,
                        &listen_v6,
                        effective_port,
                    ) {
                        Ok(plan) => {
                            let host = desk_utils::network::resolve_local_connect_host(&plan);
                            format!("ws://{host}:{effective_port}/api/desk/signaling")
                        }
                        Err(err) => {
                            warn!("[Proxy] Invalid local listener config: {err}");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                    }
                };

                // The local loopback is not the manager link, so fatal device-quota
                // rejection is disabled here.
                let display_url = redact_token_in_url(&local_url);
                if let Err(_error) = maintain_proxy_connection(
                    settings.clone(),
                    &router_ctx,
                    local_url,
                    local_token,
                    LinkStateHandle::None,
                    None,
                    None,
                    RemoteAccessCentralLink::Local,
                    &credential_scopes,
                    exec_pty_carriers.clone(),
                )
                .await
                {
                    warn!("[Proxy] Local signaling connection to {display_url} failed");
                }

                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        })
    };

    let remote_sig_handle = {
        let settings = settings.clone();
        let router_ctx = router_ctx.clone();
        let remote_signaling_link_state = remote_signaling_link_state.clone();
        let credential_scopes = credential_scopes.clone();
        let exec_pty_carriers = Arc::clone(&exec_pty_carriers);
        actix_web::rt::spawn(async move {
            let mut outbound_changes = router_ctx.settings_coordinator.subscribe_outbound();
            loop {
                outbound_changes.borrow_and_update();
                let (signaling_url, signaling_token, require_secure_signaling) = {
                    let s = settings.read().await;
                    (
                        s.system.signaling_url.clone(),
                        s.system.signaling_token.clone(),
                        s.system.require_secure_signaling,
                    )
                };

                if let (Some(url), Some(token)) = (signaling_url, signaling_token)
                    && !url.is_empty()
                    && !token.is_empty()
                {
                    let outcome = maintain_proxy_connection(
                        settings.clone(),
                        &router_ctx,
                        url.clone(),
                        token.clone(),
                        LinkStateHandle::RemoteSignal(remote_signaling_link_state.clone()),
                        None,
                        Some(outbound_changes.clone()),
                        RemoteAccessCentralLink::RemoteSignal,
                        &credential_scopes,
                        exec_pty_carriers.clone(),
                    )
                    .await;

                    match outcome {
                        Ok(ProxyConnectionOutcome::Reconfigured) => {
                            remote_signaling_link_state.clear().await;
                            continue;
                        }
                        Ok(ProxyConnectionOutcome::FatalReject { .. }) => {
                            // OSS remote signaling rejected client version (`126`):
                            // park until manual retry or outbound target reconfiguration.
                            tokio::select! {
                                _ = remote_signaling_link_state.await_retry() => {}
                                _ = wait_for_outbound_reconfigure(
                                    &settings,
                                    RemoteAccessCentralLink::RemoteSignal,
                                    &url,
                                    &token,
                                    require_secure_signaling,
                                    &mut outbound_changes,
                                ) => {}
                            }
                            remote_signaling_link_state.clear().await;
                            continue;
                        }
                        _ => {}
                    }

                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        _ = wait_for_outbound_reconfigure(
                            &settings,
                            RemoteAccessCentralLink::RemoteSignal,
                            &url,
                            &token,
                            require_secure_signaling,
                            &mut outbound_changes,
                        ) => {}
                    }
                    continue;
                }

                sleep_or_outbound_changed(Duration::from_secs(5), &mut outbound_changes).await;
            }
        })
    };

    let remote_mgr_handle = {
        let settings = settings.clone();
        let router_ctx = router_ctx.clone();
        let manager_link_state = manager_link_state.clone();
        let manager_link_gate = manager_link_gate.clone();
        let credential_scopes = credential_scopes.clone();
        let exec_pty_carriers = Arc::clone(&exec_pty_carriers);
        actix_web::rt::spawn(async move {
            let mut outbound_changes = router_ctx.settings_coordinator.subscribe_outbound();
            let mut manager_reconnect_attempt = 0_u32;
            let mut suspended_recovery_attempt = 0_u32;
            let mut suspended_recovery = false;
            loop {
                outbound_changes.borrow_and_update();
                let (manager_url, manager_api_token, manager_enabled, require_secure_signaling) = {
                    let s = settings.read().await;
                    (
                        s.system.manager_url.clone(),
                        s.system.manager_api_token.clone(),
                        s.system.manager_enabled,
                        s.system.require_secure_signaling,
                    )
                };

                if manager_link_should_connect(&manager_url, &manager_api_token, manager_enabled)
                    && let (Some(url), Some(token)) = (manager_url, manager_api_token)
                {
                    // The manager link is the only one that enforces fatal
                    // device-quota rejection (`remote_mgr_handle` is the sole manager
                    // injection point). It is also gated by the shared
                    // `ManagerLinkGate`, so disabling the manager connection at
                    // runtime tears the current WebSocket down.
                    let outcome = maintain_proxy_connection(
                        settings.clone(),
                        &router_ctx,
                        url.clone(),
                        token.clone(),
                        LinkStateHandle::Manager(manager_link_state.clone()),
                        Some(manager_link_gate.subscribe()),
                        Some(outbound_changes.clone()),
                        RemoteAccessCentralLink::Manager,
                        &credential_scopes,
                        exec_pty_carriers.clone(),
                    )
                    .await;

                    match outcome {
                        Ok(ProxyConnectionOutcome::Reconfigured) => {
                            manager_link_state.clear().await;
                            manager_reconnect_attempt = 0;
                            suspended_recovery_attempt = 0;
                            suspended_recovery = false;
                            continue;
                        }
                        Ok(ProxyConnectionOutcome::FatalReject { .. }) => {
                            // Terminal token rejection cannot heal under the same
                            // credential. Park until explicit replacement/retry or
                            // outbound target reconfiguration.
                            tokio::select! {
                                _ = manager_link_state.await_retry() => {}
                                _ = wait_for_outbound_reconfigure(
                                    &settings,
                                    RemoteAccessCentralLink::Manager,
                                    &url,
                                    &token,
                                    require_secure_signaling,
                                    &mut outbound_changes,
                                ) => {}
                            }
                            manager_link_state.clear().await;
                            manager_reconnect_attempt = 0;
                            suspended_recovery_attempt = 0;
                            suspended_recovery = false;
                            continue;
                        }
                        Ok(ProxyConnectionOutcome::CredentialSuspended { .. }) => {
                            // Reversible owner/token state: retry the same token on
                            // a deliberately slow lane, never reissue it.
                            suspended_recovery = true;
                            let delay = next_suspended_recovery_delay(
                                &mut suspended_recovery_attempt,
                                rand::random(),
                            );
                            if sleep_or_outbound_reconfigure(
                                delay,
                                &settings,
                                RemoteAccessCentralLink::Manager,
                                &url,
                                &token,
                                require_secure_signaling,
                                &mut outbound_changes,
                            )
                            .await
                            {
                                suspended_recovery = false;
                                suspended_recovery_attempt = 0;
                                manager_reconnect_attempt = 0;
                            }
                            continue;
                        }
                        Ok(ProxyConnectionOutcome::Closed) => {
                            suspended_recovery = false;
                            suspended_recovery_attempt = 0;
                            manager_reconnect_attempt = 0;
                        }
                        Ok(ProxyConnectionOutcome::CredentialExpired) => {
                            suspended_recovery = false;
                            suspended_recovery_attempt = 0;
                            manager_reconnect_attempt = 0;
                            let delay = credential_expiry_reconnect_delay(
                                lease_expiry_reconnect_jitter_ms(rand::random()),
                            );
                            let _ = sleep_or_outbound_reconfigure(
                                delay,
                                &settings,
                                RemoteAccessCentralLink::Manager,
                                &url,
                                &token,
                                require_secure_signaling,
                                &mut outbound_changes,
                            )
                            .await;
                            continue;
                        }
                        Err(_) if suspended_recovery => {
                            let delay = next_suspended_recovery_delay(
                                &mut suspended_recovery_attempt,
                                rand::random(),
                            );
                            if sleep_or_outbound_reconfigure(
                                delay,
                                &settings,
                                RemoteAccessCentralLink::Manager,
                                &url,
                                &token,
                                require_secure_signaling,
                                &mut outbound_changes,
                            )
                            .await
                            {
                                suspended_recovery = false;
                                suspended_recovery_attempt = 0;
                                manager_reconnect_attempt = 0;
                            }
                            continue;
                        }
                        Err(_) => {}
                    }

                    let delay = manager_host_reconnect_delay(
                        manager_reconnect_attempt,
                        manager_reconnect_jitter_ms(rand::random()),
                    );
                    manager_reconnect_attempt = manager_reconnect_attempt.saturating_add(1);
                    if sleep_or_outbound_reconfigure(
                        delay,
                        &settings,
                        RemoteAccessCentralLink::Manager,
                        &url,
                        &token,
                        require_secure_signaling,
                        &mut outbound_changes,
                    )
                    .await
                    {
                        manager_reconnect_attempt = 0;
                    }
                    continue;
                }

                sleep_or_outbound_changed(Duration::from_secs(5), &mut outbound_changes).await;
            }
        })
    };

    let support_handle = actix_web::rt::spawn(async move {
        loop {
            serve_support_session(&settings, &upstreams, &support_link_state).await;
        }
    });

    let mut worker_output = WorkerOutputState::default();
    let mut retired_workers = worker_mgr.take_retired_worker_receiver();
    loop {
        let worker_message = tokio::select! {
            message = worker_rx.recv() => match message {
                Some(message) => message,
                None => break,
            },
            Some(retired) = next_retired_worker(&mut retired_workers) => {
                requester_replies::end_for_retired_worker(&router_ctx, &retired);
                exec_completion::settle_retired_worker(&router_ctx, &exec_pty_carriers, retired)
                    .await;
                continue;
            }
        };
        handle_worker_message(
            &router_ctx,
            &exec_pty_carriers,
            &mut worker_output,
            worker_message,
        )
        .await;
    }

    #[cfg(target_os = "linux")]
    if let Some(runtime) = crate::daemon::linux_exec_pty::runtime() {
        runtime.stop_all().await;
    }
    local_handle.abort();
    remote_sig_handle.abort();
    remote_mgr_handle.abort();
    support_handle.abort();
    credential_expiry_handle.abort();

    info!("Signaling proxy stopped");
    Ok(())
}

async fn sleep_or_outbound_changed(delay: Duration, rx: &mut watch::Receiver<()>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        changed = rx.changed() => changed.is_ok(),
    }
}

async fn sleep_or_outbound_reconfigure(
    delay: Duration,
    settings: &SharedSettings,
    lane: RemoteAccessCentralLink,
    url: &str,
    token: &str,
    require_secure_signaling: bool,
    rx: &mut watch::Receiver<()>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = wait_for_outbound_reconfigure(
            settings,
            lane,
            url,
            token,
            require_secure_signaling,
            rx,
        ) => true,
    }
}

/// Issue and revoke the support code for one locally requested support session.
async fn serve_support_session(
    settings: &web::Data<SharedSettings>,
    upstreams: &crate::daemon::upstreams::Upstreams,
    support_link_state: &SupportLinkState,
) {
    support_link_state.wait_for_start().await;

    let (manager_url, manager_api_token, manager_enabled) = {
        let s = settings.read().await;
        (
            s.system.manager_url.clone(),
            s.system.manager_api_token.clone(),
            s.system.manager_enabled,
        )
    };

    // Support codes are minted only by a central brain (the manager),
    // so a request is meaningful only when the manager link is on.
    if manager_link_should_connect(&manager_url, &manager_api_token, manager_enabled) {
        match SignalingModel::new_request(SignalingType::RequestSupportCode, None, None::<&()>) {
            Ok(model) => {
                support_link_state
                    .begin_request(model.request_id.clone())
                    .await;
                match serde_json::to_string(&model) {
                    Ok(text) => {
                        upstreams.to_manager(text);
                    }
                    Err(e) => {
                        warn!("[support] failed to serialise RequestSupportCode: {e}")
                    }
                }
            }
            Err(e) => warn!("[support] failed to build RequestSupportCode: {e}"),
        }
    } else {
        warn!("[support] start requested but the manager link is not configured or is disabled");
    }

    // Park until the local user ends support (or the inbound
    // `SupportCodeIssued` TTL-expiry timer flips the state inactive).
    // There is no dedicated upstream to tear down; an in-flight
    // supporter session ends on its own grant TTL.
    support_link_state.wait_for_stop().await;

    // Ask the manager to revoke the code so it can no longer be
    // redeemed the moment support ends, instead of only ageing out on
    // its TTL. Best-effort: if the code never arrived there is nothing
    // to revoke, and an already-expired code revokes to a no-op.
    if let Some(snapshot) = support_link_state.snapshot().await {
        let payload = desk_signal_facade::model::support::RevokeSupportCodeData {
            code: snapshot.code,
        };
        match SignalingModel::new_request(SignalingType::RevokeSupportCode, None, Some(&payload)) {
            Ok(model) => match serde_json::to_string(&model) {
                Ok(text) => {
                    upstreams.to_manager(text);
                }
                Err(e) => {
                    warn!("[support] failed to serialise RevokeSupportCode: {e}")
                }
            },
            Err(e) => warn!("[support] failed to build RevokeSupportCode: {e}"),
        }
    }

    support_link_state.finish().await;
}

async fn cancel_pty_worker(
    worker_mgr: &WorkerManager,
    cancel: crate::daemon::exec_pty_carrier::CarrierCancellation,
) {
    let generation = cancel.execution_generation.clone();
    let stream_id = cancel.stream_id.clone();
    let result = match cancel.into_dispatch() {
        crate::daemon::exec_pty_carrier::CarrierDispatch::Worker {
            worker_key,
            command,
        } => match worker_key.as_ref() {
            Some(key) => {
                worker_mgr
                    .send_to_session_worker(&key.session, command)
                    .await
            }
            None => worker_mgr.send_to_worker(command).await,
        },
        crate::daemon::exec_pty_carrier::CarrierDispatch::Daemon { control, frame } => control
            .send(frame)
            .await
            .map_err(|error| format!("daemon PTY control lane closed: {error}")),
    };
    if let Err(error) = result {
        warn!(
            "[exec-pty] failed to cancel generation={} stream={} after carrier rejection: {}",
            generation, stream_id, error
        );
    }
}

#[cfg(test)]
mod handshake_tests;

mod worker_output;
pub(super) use worker_output::{WorkerOutputState, handle_worker_message};

mod browser_replies;
use browser_replies::*;

mod responses;

mod resident_output;
use responses::*;

mod exec_completion;

mod requester_replies;

mod connection_policy;
use connection_policy::*;

mod connection_loop;
use connection_loop::*;

mod remote_access_link;
use remote_access_link::*;

mod authorization;
use authorization::*;

mod central_authorization;
use central_authorization::*;

pub(crate) mod inbound;
use inbound::*;

/// The variant name of a worker message, for logs. Only the name: payloads
/// can carry clipboard text, terminal output or file contents.
fn worker_message_kind(message: &WorkerToService) -> String {
    let rendered = format!("{message:?}");
    rendered
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Resident-worker messages about the worker or the device rather than one
/// connection; they are forwarded without a connection the worker owns.
/// Readiness describes what the device can do, so it must reach the central
/// even while no connection is bound to the worker.
fn resident_global_control(message: &WorkerToService) -> bool {
    matches!(
        message,
        WorkerToService::Ready
            | WorkerToService::Heartbeat(_)
            | WorkerToService::Capabilities(_)
            | WorkerToService::LinuxAiInputEndpoint(_)
            | WorkerToService::ComputerTurnQuery(_)
            | WorkerToService::DesktopChanged(_)
            | WorkerToService::InteractiveRouteApplied(_)
            | WorkerToService::RemoteAccessStateApplied(_)
            | WorkerToService::LocaleApplied(_)
            | WorkerToService::SecurityPolicyApplied(_)
            | WorkerToService::ComputerUseLocalPolicyApplied(_)
            | WorkerToService::ComputerUseReadinessUpdated(_)
            // The Wayland Portal state gates remote-desktop admission and the
            // local console's authorization card, with or without a connection.
            | WorkerToService::WaylandPortalStatus(_)
            // Answered only when it matches the pending request's worker and
            // incarnation, so it needs no bound connection.
            | WorkerToService::DesktopActionsInterrupted { .. }
            | WorkerToService::ExecSandboxLabelsRevoked(_)
    )
}

#[cfg(test)]
mod tests;
