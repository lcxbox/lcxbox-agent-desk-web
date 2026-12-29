//! Lifecycle of one outbound signaling-proxy connection.

use super::*;
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};

struct OutstandingHeartbeat {
    request_id: String,
    deadline: tokio::time::Instant,
}

/// A manager credential probe is completed only by the dedicated heartbeat
/// response type carrying the same correlation id.  Keeping this predicate
/// separate prevents a request echo or an unrelated frame from renewing (or
/// invalidating) the credential lease.
pub(super) fn is_correlated_heartbeat_ack(model: &SignalingModel, request_id: &str) -> bool {
    model.request_id == request_id && model.signaling_type == SignalingType::HeartbeatAcknowledged
}

#[derive(Clone, Default)]
pub(super) enum LinkStateHandle {
    #[default]
    None,
    Manager(Arc<ManagerLinkState>),
    RemoteSignal(Arc<RemoteSignalingLinkState>),
}

impl LinkStateHandle {
    async fn clear(&self) {
        match self {
            Self::None => {}
            Self::Manager(state) => state.clear().await,
            Self::RemoteSignal(state) => state.clear().await,
        }
    }

    async fn record_fatal(&self, error_code: i32, message: String) {
        match self {
            Self::None => {}
            Self::Manager(state) => state.record_fatal(error_code, message).await,
            Self::RemoteSignal(state) => state.record_fatal(error_code, message).await,
        }
    }
}

pub(super) async fn teardown_manager_members(
    router_ctx: &RouterContext,
    members: &[String],
    reason: &str,
) {
    for connection_id in members {
        if let Some(coordinator) = router_ctx.host_control_hub.remote_access_coordinator() {
            if let Err(error) = coordinator.disconnect_connection(connection_id).await {
                warn!(
                    "[credential-proof] could not disconnect {connection_id} through coordinator: \
                     {error}"
                );
            }
        } else {
            crate::daemon::pc_manager::force_disconnect_connection(
                &router_ctx.pc_registry,
                &router_ctx.worker_mgr,
                router_ctx.virtual_display.as_ref(),
                connection_id,
                reason,
            )
            .await;
            router_ctx
                .host_control_hub
                .cancel_pending_for_connection(connection_id);
        }
    }
}

async fn teardown_link_sessions(
    router_ctx: &RouterContext,
    identity: &str,
    extra_members: &[String],
    reason: &str,
) {
    let mut ids = std::collections::BTreeSet::new();
    ids.extend(
        router_ctx
            .pc_registry
            .connections_for_origin(&router_ctx.admission_origin)
            .await,
    );
    ids.extend(router_ctx.upstreams.end_active_for_identity(identity));
    ids.extend(extra_members.iter().cloned());
    let members: Vec<String> = ids.into_iter().collect();
    for connection_id in &members {
        if router_ctx
            .pc_registry
            .is_terminal_connection(connection_id)
            .await
        {
            let payload = desk_ipc_protocol::message::CloseTerminalPayload {
                connection_id: connection_id.clone(),
            };
            if let Err(error) = router_ctx
                .worker_mgr
                .send_to_connection_worker(
                    connection_id,
                    desk_ipc_protocol::message::ServiceToWorker::CloseTerminal(payload),
                )
                .await
            {
                debug!("[Proxy] failed to close terminal {connection_id} on {reason}: {error}");
            }
        }
    }
    teardown_manager_members(router_ctx, &members, reason).await;
}

pub(super) fn outbound_target_changed(
    settings: &crate::model::settings::Settings,
    lane: RemoteAccessCentralLink,
    url: &str,
    token: &str,
    require_secure_signaling: bool,
) -> bool {
    match lane {
        RemoteAccessCentralLink::Manager => {
            settings.system.manager_url.as_deref() != Some(url)
                || settings.system.manager_api_token.as_deref() != Some(token)
                || !manager_link_should_connect(
                    &settings.system.manager_url,
                    &settings.system.manager_api_token,
                    settings.system.manager_enabled,
                )
                || settings.system.require_secure_signaling != require_secure_signaling
        }
        RemoteAccessCentralLink::RemoteSignal => {
            settings.system.signaling_url.as_deref() != Some(url)
                || settings.system.signaling_token.as_deref() != Some(token)
                || settings.system.require_secure_signaling != require_secure_signaling
        }
        RemoteAccessCentralLink::Local | RemoteAccessCentralLink::None => false,
    }
}

pub(super) async fn wait_for_outbound_reconfigure(
    settings: &SharedSettings,
    lane: RemoteAccessCentralLink,
    url: &str,
    token: &str,
    require_secure_signaling: bool,
    rx: &mut watch::Receiver<()>,
) {
    if !matches!(
        lane,
        RemoteAccessCentralLink::Manager | RemoteAccessCentralLink::RemoteSignal
    ) {
        std::future::pending::<()>().await;
    }
    loop {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        let changed = {
            let current = settings.read().await;
            outbound_target_changed(&current, lane, url, token, require_secure_signaling)
        };
        if changed {
            return;
        }
    }
}

async fn teardown_for_outbound_reconfigure(
    router_ctx: &RouterContext,
    manager_credential_link: Option<
        &crate::daemon::manager_credential_scope::ManagerCredentialLink,
    >,
    identity_ref: &str,
    lane: RemoteAccessCentralLink,
    signaling_url: &str,
) {
    info!(
        "[Proxy] Outbound target changed; closing {}",
        redact_token_in_url(signaling_url)
    );
    let members = if let Some(link) = manager_credential_link {
        link.invalidate(crate::daemon::manager_credential_scope::CredentialScopeState::Revoked)
            .await
    } else {
        Vec::new()
    };
    let reason = match lane {
        RemoteAccessCentralLink::Manager => "manager-link-reconfigured",
        RemoteAccessCentralLink::RemoteSignal => "remote-signaling-reconfigured",
        _ => "outbound-reconfigured",
    };
    teardown_link_sessions(router_ctx, identity_ref, &members, reason).await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn maintain_proxy_connection(
    settings: web::Data<SharedSettings>,
    router_ctx: &RouterContext,
    signaling_url: String,
    auth_token: String,
    link_state: LinkStateHandle,
    manager_link_enabled_rx: Option<watch::Receiver<bool>>,
    outbound_changes: Option<watch::Receiver<()>>,
    remote_access_central_link: RemoteAccessCentralLink,
    credential_scopes: &crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry,
    exec_pty_carriers: Arc<crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry>,
) -> Result<ProxyConnectionOutcome, Box<dyn std::error::Error>> {
    maintain_proxy_connection_inner(
        settings,
        router_ctx,
        signaling_url,
        auth_token,
        link_state,
        manager_link_enabled_rx,
        outbound_changes,
        remote_access_central_link,
        credential_scopes,
        exec_pty_carriers,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn maintain_proxy_connection_with_pty_link_for_test(
    settings: web::Data<SharedSettings>,
    router_ctx: &RouterContext,
    signaling_url: String,
    auth_token: String,
    link_state: LinkStateHandle,
    manager_link_enabled_rx: Option<watch::Receiver<bool>>,
    outbound_changes: Option<watch::Receiver<()>>,
    remote_access_central_link: RemoteAccessCentralLink,
    credential_scopes: &crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry,
    exec_pty_carriers: Arc<crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry>,
    pty_link_tx: tokio::sync::oneshot::Sender<crate::daemon::exec_pty_carrier::PtyCarrierLinkId>,
) -> Result<ProxyConnectionOutcome, Box<dyn std::error::Error>> {
    maintain_proxy_connection_inner(
        settings,
        router_ctx,
        signaling_url,
        auth_token,
        link_state,
        manager_link_enabled_rx,
        outbound_changes,
        remote_access_central_link,
        credential_scopes,
        exec_pty_carriers,
        Some(pty_link_tx),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn maintain_proxy_connection_inner(
    settings: web::Data<SharedSettings>,
    router_ctx: &RouterContext,
    signaling_url: String,
    auth_token: String,
    // Records the fatal rejection for the host UI on Manager or RemoteSignal links.
    link_state: LinkStateHandle,
    // Set only for the manager and support upstreams. When present, the current
    // connection is torn down the moment the shared `ManagerLinkGate` flips to
    // `false` (the host disabling the manager connection at runtime). `None` for
    // the local loopback and the remote-signaling link, which the manager toggle
    // does not govern.
    mut manager_link_enabled_rx: Option<watch::Receiver<bool>>,
    // Observed alongside the target snapshot taken before dialing so a commit
    // that switches URL, token, or transport security tears the old link down.
    outbound_changes: Option<watch::Receiver<()>>,
    // Candidate kind used to elect exactly one authoritative mirror dynamically:
    // manager > configured remote signal > embedded local signal.
    remote_access_central_link: RemoteAccessCentralLink,
    credential_scopes: &crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry,
    exec_pty_carriers: Arc<crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry>,
    #[cfg(test)] pty_link_tx: Option<
        tokio::sync::oneshot::Sender<crate::daemon::exec_pty_carrier::PtyCarrierLinkId>,
    >,
) -> Result<ProxyConnectionOutcome, Box<dyn std::error::Error>> {
    let mut outbound_changes =
        outbound_changes.unwrap_or_else(|| router_ctx.settings_coordinator.subscribe_outbound());
    // Whether the host refuses a plaintext dial to a *public* signaling / manager
    // address. Loopback / private / LAN targets (the local loopback link, a
    // self-hosted server on a LAN) stay reachable over plaintext regardless; only
    // an internet-routable plaintext target is refused when this is on.
    let require_secure_signaling = {
        let s = settings.read().await;
        s.system.require_secure_signaling
    };

    // Guard the outbound dial: the metadata floor is always blocked, and a
    // plaintext (`ws://`) scheme to a public address is refused when
    // `require_secure_signaling` is on. Normalize the URL exactly as the dial
    // does and guard the (possibly literal) target first, then resolve once
    // through the guard. Each attempt dials one fixed candidate, so the secret
    // declaration it registers describes exactly the address it reaches; a
    // fallback to the next candidate registers that candidate's declaration.
    // `allow_private` is always true here: signaling legitimately reaches LAN /
    // loopback targets.
    let url_clean = guard_and_clean_signaling_url(&signaling_url, require_secure_signaling)?;
    let recovery_lane = match remote_access_central_link {
        RemoteAccessCentralLink::Manager => "manager",
        RemoteAccessCentralLink::RemoteSignal => "remote-signal",
        RemoteAccessCentralLink::Local => "local-signal",
        RemoteAccessCentralLink::None => "untrusted",
    };
    let identity =
        crate::daemon::file_recovery_authority::bind(recovery_lane, &url_clean, &auth_token)
            .ok_or("invalid signaling authority")?;
    let (connection_tx, mut connection_rx) = tokio::sync::mpsc::unbounded_channel();
    let _registration = router_ctx.upstreams.register(
        Arc::from(identity.as_str()),
        remote_access_central_link == RemoteAccessCentralLink::Manager,
        connection_tx.clone(),
    );

    let display_name = {
        let s = settings.read().await;
        s.desk.display_name.clone()
    };
    let display_name = display_name.or_else(sysinfo::System::host_name);

    let client_id = {
        let s = settings.read().await;
        s.system.get_client_id().map_err(|e| format!("{e}"))?
    };

    // Every upstream link registers as a normal `Server` connection. Temporary
    // support no longer opens a dedicated restricted upstream: a support code is
    // requested over this same `Server` link and redeemed into a capability-scoped
    // grant, so the restriction is enforced per session rather than per link.
    let remote_desk_type = RemoteDeskTypeEnum::Server;

    let shells = crate::exec_shells::available_exec_shells();
    log::info!("[agent-exec] verified available shells: {:?}", shells);
    let peer = SignalingPeer {
        version_info: Some(VersionInfo {
            api_version: desk_server_version::SERVER_API_VERSION,
            build_number: crate::version::SERVER_BUILD_NUMBER,
            commit_hash: crate::version::SERVER_COMMIT_HASH.to_string(),
            debug_build: cfg!(debug_assertions),
        }),
        peer: PeerInfo {
            remote_desk_type,
            operation_system: Default::default(),
            display_name,
        },
        server: Some(ServerRegistration {
            client_id,
            exec_capabilities: HostExecCapabilities {
                available_exec_shells: shells,
                ..Default::default()
            },
            ai_agent_settings: Default::default(),
        }),
    };
    let credential_query = serde_urlencoded::to_string([("token", auth_token.as_str())])
        .map_err(|_| "Failed to encode signaling credential")?;

    let tls_config = Arc::new(crate::transport_guard::build_ring_tls_config());
    let scheme_is_tls = signaling_scheme_is_tls(&url_clean);
    let (target_host, target_port) = dial_host_and_port(&url_clean)?;
    let guard = crate::transport_guard::TransportGuardResolver::system(
        crate::transport_guard::TransportPolicy {
            allow_private: true,
            scheme_is_tls,
            enforce_public_tls: require_secure_signaling,
        },
    );
    let candidates = actix_tls::connect::Resolve::lookup(&guard, &target_host, target_port)
        .await
        .map_err(|error| format!("signaling target refused: {error}"))?;

    info!(
        "[Proxy] Connecting to: {}",
        redact_token_in_url(&signaling_url)
    );
    let dialed = dial_first_candidate(
        &settings,
        &candidates,
        scheme_is_tls,
        |addr, registration| {
            let mut peer = peer.clone();
            let credential_query = &credential_query;
            let url_clean = &url_clean;
            let tls_config = tls_config.clone();
            async move {
                registration.apply(&mut peer);
                let report_query = peer
                    .to_query_string()
                    .map_err(|_| "Failed to encode peer report".to_string())?;
                let connect_url = if url_clean.contains('?') {
                    format!("{url_clean}&{report_query}&{credential_query}")
                } else {
                    format!("{url_clean}?{report_query}&{credential_query}")
                };
                debug!(
                    "[Proxy] Dial endpoint: {}",
                    redact_token_in_url(&connect_url)
                );
                let tcp = actix_tls::connect::Connector::new(actix_tls::connect::Resolver::custom(
                    crate::transport_guard::PinnedResolver(addr),
                ))
                .service();
                let client = Client::builder()
                    .connector(
                        Connector::new()
                            .connector(tcp)
                            .timeout(Duration::from_secs(10))
                            .rustls_0_23(tls_config),
                    )
                    .finish();
                let (resp, framed) = client
                    .ws(&connect_url)
                    .connect()
                    .await
                    .map_err(|_| "WebSocket connect failed".to_string())?;
                let peer_server_api_version =
                    desk_signal_facade::model::version::parse_server_api_version_header(
                        resp.headers(),
                    )
                    .map_err(|error| {
                        format!(
                            "invalid {} header: {error}",
                            desk_signal_facade::model::version::HEADER_SERVER_API_VERSION
                        )
                    })?;
                if let Some(version) = peer_server_api_version
                    && version < desk_server_version::MIN_SERVER_API_VERSION
                {
                    return Err(format!(
                        "peer server API version {version} is below minimum {}",
                        desk_server_version::MIN_SERVER_API_VERSION
                    ));
                }
                Ok((framed, peer_server_api_version))
            }
        },
    )
    .await;
    let Some(((framed, peer_server_api_version), dialed_addr, advertised_registration)) = dialed
    else {
        return Err("WebSocket connect failed".into());
    };

    info!(
        "[Proxy] Connected to {}",
        redact_token_in_url(&signaling_url)
    );

    let manager_credential_link = if remote_access_central_link == RemoteAccessCentralLink::Manager
    {
        Some(credential_scopes.begin_link(&auth_token).await)
    } else {
        None
    };
    let mut credential_expiry_rx = credential_scopes.subscribe_expirations();
    let pty_link_id = crate::daemon::exec_pty_carrier::PtyCarrierLinkId::new();
    #[cfg(test)]
    if let Some(tx) = pty_link_tx {
        let _ = tx.send(pty_link_id);
    }
    let (pty_binary_tx, mut pty_binary_rx) =
        tokio::sync::mpsc::channel(crate::daemon::exec_pty_carrier::CARRIER_OUTPUT_QUEUE_CAP);
    let identity_ref = identity.clone();
    let effective_router_ctx = RouterContext {
        connection_tx: Some(connection_tx),
        file_recovery_authority: Some(identity),
        admission_origin: match remote_access_central_link {
            RemoteAccessCentralLink::Manager => {
                crate::daemon::pc_manager::AdmissionOrigin::Manager(
                    manager_credential_link
                        .as_ref()
                        .expect("manager link scope")
                        .fingerprint(),
                )
            }
            RemoteAccessCentralLink::RemoteSignal => {
                crate::daemon::pc_manager::AdmissionOrigin::RemoteSignal
            }
            RemoteAccessCentralLink::Local | RemoteAccessCentralLink::None => {
                crate::daemon::pc_manager::AdmissionOrigin::Local
            }
        },
        peer_server_api_version,
        manager_credential_link: manager_credential_link.clone(),
        receives_secrets: advertised_registration.receives_secrets,
        exec_pty_link: Some(crate::daemon::exec_pty_carrier::ExecPtyLinkContext {
            registry: exec_pty_carriers.as_ref().clone(),
            link_id: pty_link_id,
            outbound: pty_binary_tx,
        }),
        ..router_ctx.clone()
    };
    let router_ctx = &effective_router_ctx;

    // A successful (re)connection clears any prior fatal rejection so the host UI
    // stops showing the blocked state once registration goes through.
    link_state.clear().await;

    let (mut sink, mut stream) = framed.split();
    let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(30));
    heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut outstanding_heartbeat: Option<OutstandingHeartbeat> = None;
    let mut accelerated_remaining = 0_u8;
    let mut accelerated_at: Option<tokio::time::Instant> = None;
    let mut remote_access_reconcile = tokio::time::interval(Duration::from_secs(2));
    remote_access_reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut agent_capability_reconcile = tokio::time::interval(Duration::from_secs(2));
    agent_capability_reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ai_policy_changes = router_ctx.settings_coordinator.subscribe_ai_policy();
    let mut observation_policy_changes = router_ctx
        .settings_coordinator
        .subscribe_desktop_observation_policy();
    let mut observation_revocations = router_ctx
        .worker_mgr
        .subscribe_desktop_observation_revocations();
    let mut loop_outcome: Option<ProxyConnectionOutcome> = None;
    let mut credential_expired = false;

    // Close a race where the manager link is disabled after `connect()` but
    // before this read loop parks on the gate: read the current value first and
    // bail out cleanly through the shared PTY cleanup tail.
    if let Some(rx) = manager_link_enabled_rx.as_ref()
        && !*rx.borrow()
    {
        info!(
            "[Proxy] Manager link disabled; closing {}",
            redact_token_in_url(&signaling_url)
        );
        let members = if let Some(link) = manager_credential_link.as_ref() {
            link.invalidate(crate::daemon::manager_credential_scope::CredentialScopeState::Revoked)
                .await
        } else {
            Vec::new()
        };
        teardown_link_sessions(router_ctx, &identity_ref, &members, "manager-link-disabled").await;
        let _ = sink.send(awc::ws::Message::Close(None)).await;
        loop_outcome = Some(ProxyConnectionOutcome::Closed);
    }

    if loop_outcome.is_none()
        && matches!(
            remote_access_central_link,
            RemoteAccessCentralLink::Manager | RemoteAccessCentralLink::RemoteSignal
        )
        && outbound_changes.has_changed().unwrap_or(false)
    {
        outbound_changes.borrow_and_update();
        let changed = {
            let current = settings.read().await;
            outbound_target_changed(
                &current,
                remote_access_central_link,
                &signaling_url,
                &auth_token,
                require_secure_signaling,
            )
        };
        if changed {
            teardown_for_outbound_reconfigure(
                router_ctx,
                manager_credential_link.as_ref(),
                &identity_ref,
                remote_access_central_link,
                &signaling_url,
            )
            .await;
            let _ = sink.send(awc::ws::Message::Close(None)).await;
            loop_outcome = Some(ProxyConnectionOutcome::Reconfigured);
        }
    }

    if loop_outcome.is_none() {
        loop {
            tokio::select! {
                ws_msg = stream.next() => {
                    match ws_msg {
                        Some(Ok(frame)) => {
                            match frame {
                                awc::ws::Frame::Text(text) => {
                                    let Some(model) = parse_inbound(&text, router_ctx) else { continue };
                                    if let Some(link) = manager_credential_link.as_ref()
                                        && outstanding_heartbeat.as_ref().is_some_and(|heartbeat| {
                                            is_correlated_heartbeat_ack(
                                                &model,
                                                &heartbeat.request_id,
                                            )
                                        })
                                    {
                                        if model
                                                .response_state
                                                .as_ref()
                                                .is_some_and(SignalingResponseState::is_success)
                                        {
                                            outstanding_heartbeat = None;
                                            let proof = model
                                                .get_data_with_type::<
                                                    desk_signal_facade::model::credential_heartbeat::ManagerCredentialHeartbeatProof,
                                                >()
                                                .ok()
                                                .flatten();
                                            if proof.is_some_and(|proof| proof.is_supported())
                                                && link.accept_proof().await
                                            {
                                                accelerated_remaining = 0;
                                                accelerated_at = None;
                                            } else {
                                                link.proof_unavailable().await;
                                                if accelerated_remaining == 0 {
                                                    accelerated_remaining = 3;
                                                    accelerated_at = Some(
                                                        tokio::time::Instant::now()
                                                            + accelerated_probe_phase(
                                                                rand::random::<u64>(),
                                                            ),
                                                    );
                                                } else if accelerated_remaining > 0 {
                                                    accelerated_at = Some(
                                                        tokio::time::Instant::now()
                                                            + Duration::from_secs(10),
                                                    );
                                                }
                                            }
                                            continue;
                                        }
                                        if let Some(response) = model.response_state.as_ref()
                                            && (response.error_code
                                                == DeskErrorCode::MANAGER_CREDENTIAL_REVOKED.code()
                                                || response.error_code
                                                    == DeskErrorCode::MANAGER_CREDENTIAL_SUSPENDED
                                                        .code()
                                                || response.error_code
                                                    == DeskErrorCode::CLIENT_VERSION_REJECTED.code())
                                        {
                                            let suspended = response.error_code
                                                == DeskErrorCode::MANAGER_CREDENTIAL_SUSPENDED.code();
                                            let version_rejected = response.error_code
                                                == DeskErrorCode::CLIENT_VERSION_REJECTED.code();
                                            let scope_state = if suspended {
                                                crate::daemon::manager_credential_scope::CredentialScopeState::Suspended
                                            } else {
                                                crate::daemon::manager_credential_scope::CredentialScopeState::Revoked
                                            };
                                            let members = link.invalidate(scope_state).await;
                                            let reason = if suspended {
                                                "manager-credential-suspended"
                                            } else if version_rejected {
                                                "manager-client-version-rejected"
                                            } else {
                                                "manager-credential-revoked"
                                            };
                                            teardown_link_sessions(
                                                router_ctx,
                                                &identity_ref,
                                                &members,
                                                reason,
                                            )
                                            .await;
                                            let message = response.message.clone().unwrap_or_else(|| {
                                                if suspended {
                                                    "Manager credential is temporarily suspended"
                                                } else if version_rejected {
                                                    "Host client version rejected by central policy"
                                                } else {
                                                    "Manager credential is no longer valid"
                                                }
                                                .to_string()
                                            });
                                            link_state
                                                .record_fatal(response.error_code, message.clone())
                                                .await;
                                            let _ = sink.send(awc::ws::Message::Close(None)).await;
                                            loop_outcome = Some(if suspended {
                                                ProxyConnectionOutcome::CredentialSuspended {
                                                    error_code: response.error_code,
                                                    message,
                                                }
                                            } else {
                                                ProxyConnectionOutcome::FatalReject {
                                                    error_code: response.error_code,
                                                    message,
                                                }
                                            });
                                            break;
                                        }
                                    }
                                    if consume_remote_access_ack(
                                        &model, &router_ctx.host_control_hub, &settings, remote_access_central_link,
                                    ).await {
                                        continue;
                                    }
                                    match handle_inbound_frame(model, router_ctx).await {
                                        InboundOutcome::Continue => {}
                                        InboundOutcome::FatalReject { error_code, message } => {
                                            warn!(
                                                "[Proxy] Upstream rejected registration (code {error_code}); stopping auto-reconnect until manual retry"
                                            );
                                            let members = if let Some(link) =
                                                manager_credential_link.as_ref()
                                            {
                                                link.invalidate(
                                                    crate::daemon::manager_credential_scope::CredentialScopeState::Revoked,
                                                )
                                                .await
                                            } else {
                                                Vec::new()
                                            };
                                            teardown_link_sessions(
                                                router_ctx,
                                                &identity_ref,
                                                &members,
                                                "fatal-registration-reject",
                                            )
                                            .await;
                                            link_state.record_fatal(error_code, message.clone()).await;
                                            let _ = sink.send(awc::ws::Message::Close(None)).await;
                                            loop_outcome = Some(ProxyConnectionOutcome::FatalReject {
                                                error_code,
                                                message,
                                            });
                                            break;
                                        }
                                    }
                                }
                                awc::ws::Frame::Binary(bytes) => {
                                    let frame = match desk_agent_protocol::exec_pty_wire::decode(&bytes) {
                                        Ok(frame) => frame,
                                        Err(error) => {
                                            warn!(
                                                "[exec-pty] invalid binary frame on upstream link; closing link: {error}"
                                            );
                                            break;
                                        }
                                    };
                                    let stream_id = frame.stream_id().to_string();
                                    let generation = frame.execution_generation().to_string();
                                    match exec_pty_carriers.accept_upstream_frame(pty_link_id, frame) {
                                        Ok(crate::daemon::exec_pty_carrier::CarrierDispatch::Worker {
                                            worker_key,
                                            command,
                                        }) => {
                                            let dispatch = match worker_key.as_ref() {
                                                Some(key) => router_ctx
                                                    .worker_mgr
                                                    .send_to_session_worker(&key.session, command)
                                                    .await,
                                                None => router_ctx.worker_mgr.send_to_worker(command).await,
                                            };
                                            if let Err(error) = dispatch {
                                                warn!(
                                                    "[exec-pty] input dispatch failed generation={} stream={} error={}",
                                                    generation, stream_id, error
                                                );
                                                if let Some(cancel) = exec_pty_carriers.remove_stream(
                                                    &stream_id,
                                                    desk_agent_protocol::exec_pty::PtyCloseReason::SessionStale,
                                                ) {
                                                    super::cancel_pty_worker(
                                                        &router_ctx.worker_mgr,
                                                        cancel,
                                                    )
                                                    .await;
                                                }
                                            }
                                        }
                                        Ok(crate::daemon::exec_pty_carrier::CarrierDispatch::Daemon {
                                            control,
                                            frame,
                                        }) => {
                                            if control.try_send(frame).is_err() {
                                                warn!(
                                                    "[exec-pty] daemon control lane unavailable generation={} stream={}",
                                                    generation, stream_id
                                                );
                                                if let Some(cancel) = exec_pty_carriers.remove_stream(
                                                    &stream_id,
                                                    desk_agent_protocol::exec_pty::PtyCloseReason::SlowConsumer,
                                                ) {
                                                    super::cancel_pty_worker(
                                                        &router_ctx.worker_mgr,
                                                        cancel,
                                                    )
                                                    .await;
                                                }
                                            }
                                        }
                                        Err(error) => {
                                            warn!(
                                                "[exec-pty] upstream frame rejected generation={} stream={} error={}",
                                                generation, stream_id, error
                                            );
                                            if let Some(cancel) = exec_pty_carriers.remove_stream(
                                                &stream_id,
                                                error.close_reason(),
                                            ) {
                                                super::cancel_pty_worker(
                                                    &router_ctx.worker_mgr,
                                                    cancel,
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                                awc::ws::Frame::Ping(data) => {
                                    let _ = sink.send(awc::ws::Message::Pong(data)).await;
                                }
                                awc::ws::Frame::Close(_) => {
                                    info!("[Proxy] WS close frame received");
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Some(Err(e)) => {
                            error!("[Proxy] WS error: {e}");
                            break;
                        }
                        None => {
                            warn!("[Proxy] WS stream closed");
                            break;
                        }
                    }
                }

                private = connection_rx.recv() => {
                    // The context holds a sender for as long as this loop runs.
                    let Some(text) = private else {
                        break;
                    };
                    if let Err(e) = sink.send(awc::ws::Message::Text(text.into())).await {
                        error!("[Proxy] WS send error: {e}");
                        break;
                    }
                }

                pty_binary = pty_binary_rx.recv() => {
                    let Some(frame) = pty_binary else {
                        break;
                    };
                    if let Err(error) = sink.send(awc::ws::Message::Binary(frame.into())).await {
                        warn!("[exec-pty] upstream binary send failed: {error}");
                        break;
                    }
                }

                _ = heartbeat_tick.tick(), if manager_credential_link.is_some()
                    && outstanding_heartbeat.is_none()
                    && accelerated_remaining == 0 => {
                    let heartbeat = SignalingModel::new_request::<()>(
                        SignalingType::SendHeartbeat,
                        None,
                        None,
                    )
                    .map_err(|error| format!("could not build manager heartbeat: {error}"))?;
                    let request_id = heartbeat.request_id.clone();
                    sink.send(awc::ws::Message::Text(
                        serde_json::to_string(&heartbeat)?.into(),
                    ))
                    .await?;
                    outstanding_heartbeat = Some(OutstandingHeartbeat {
                        request_id,
                        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                    });
                }

                _ = async {
                    match accelerated_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if manager_credential_link.is_some()
                    && outstanding_heartbeat.is_none()
                    && accelerated_remaining > 0 => {
                    let heartbeat = SignalingModel::new_request::<()>(
                        SignalingType::SendHeartbeat,
                        None,
                        None,
                    )
                    .map_err(|error| format!("could not build manager heartbeat: {error}"))?;
                    let request_id = heartbeat.request_id.clone();
                    sink.send(awc::ws::Message::Text(
                        serde_json::to_string(&heartbeat)?.into(),
                    ))
                    .await?;
                    accelerated_remaining = accelerated_remaining.saturating_sub(1);
                    accelerated_at = None;
                    outstanding_heartbeat = Some(OutstandingHeartbeat {
                        request_id,
                        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
                    });
                }

                _ = async {
                    match outstanding_heartbeat.as_ref() {
                        Some(heartbeat) => tokio::time::sleep_until(heartbeat.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if manager_credential_link.is_some() && outstanding_heartbeat.is_some() => {
                    outstanding_heartbeat = None;
                    if let Some(link) = manager_credential_link.as_ref() {
                        link.proof_unavailable().await;
                        if accelerated_remaining == 0 {
                            accelerated_remaining = 3;
                            accelerated_at = Some(
                                tokio::time::Instant::now()
                                    + accelerated_probe_phase(rand::random::<u64>()),
                            );
                        } else if accelerated_remaining > 0 {
                            accelerated_at = Some(
                                tokio::time::Instant::now() + Duration::from_secs(10),
                            );
                        }
                    }
                }

                expiry = credential_expiry_rx.recv(), if manager_credential_link.is_some() => {
                    if let (Ok(expiry), Some(link)) = (expiry, manager_credential_link.as_ref())
                        && expiry.belongs_to(link)
                    {
                        teardown_link_sessions(
                            router_ctx,
                            &identity_ref,
                            &expiry.members,
                            "manager-credential-proof-expired",
                        )
                        .await;
                        let _ = sink.send(awc::ws::Message::Close(None)).await;
                        credential_expired = true;
                        break;
                    }
                }

                _ = remote_access_reconcile.tick(), if remote_access_central_link != RemoteAccessCentralLink::None => {
                    if remote_access_link_is_primary(&settings, remote_access_central_link).await
                        && let Some(frame) = pending_remote_access_frame(&router_ctx.host_control_hub)
                        && let Err(error) = sink.send(awc::ws::Message::Text(frame.into())).await
                    {
                        error!("[remote-access] central mirror send failed: {error}");
                        break;
                    }
                }

                // These values are registration metadata used by the central model
                // schema, the plan sealer and the secret release. Reconnect when the
                // locally authoritative settings change so new work never observes
                // stale connection-time capabilities. A saved AI policy is checked at
                // once; the timer is the backstop for every other change.
                _ = registration_recheck(&mut agent_capability_reconcile, &mut ai_policy_changes) => {
                    let current_registration = {
                        let settings = settings.read().await;
                        RegistrationMetadata::current(&settings, dialed_addr.ip(), scheme_is_tls)
                    };
                    if current_registration != advertised_registration {
                        info!(
                            "[agent-exec] registration metadata changed from {:?} to {:?}; reconnecting {}",
                            advertised_registration,
                            current_registration,
                            redact_token_in_url(&signaling_url)
                        );
                        let _ = sink.send(awc::ws::Message::Close(None)).await;
                        break;
                    }
                }

                Ok(()) = observation_policy_changes.changed() => {
                    let allowed = {
                        let current = settings.read().await;
                        current.ai_agent.enabled
                            && current.collection_policy.allow_screen
                            && current.computer_use.observation_enabled()
                            && current.computer_use.allowed_application_paths.is_empty()
                    };
                    if !allowed {
                        signaling_router::emit_desktop_observation_revocation_to_central(
                            router_ctx,
                            &identity_ref,
                            desk_agent_protocol::desktop_observation::DesktopObservationRevokeReason::PolicyRevoked,
                            None,
                            None,
                        )
                        .await;
                    }
                }

                revoked = observation_revocations.recv() => {
                    let reason = match revoked {
                        Ok(reason) => reason,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            desk_agent_protocol::desktop_observation::DesktopObservationRevokeReason::MediaPaused
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    signaling_router::emit_desktop_observation_revocation_to_central(
                        router_ctx,
                        &identity_ref,
                        reason,
                        None,
                        None,
                    )
                    .await;
                }

                // Manager / support upstreams only: tear the connection down when the
                // host disables the manager link at runtime. `None` links resolve a
                // never-completing future, so this branch is inert for them.
                _ = wait_manager_link_disabled(&mut manager_link_enabled_rx) => {
                    info!(
                        "[Proxy] Manager link disabled; closing {}",
                        redact_token_in_url(&signaling_url)
                    );
                    let members = if let Some(link) = manager_credential_link.as_ref() {
                        link.invalidate(
                            crate::daemon::manager_credential_scope::CredentialScopeState::Revoked,
                        )
                        .await
                    } else {
                        Vec::new()
                    };
                    teardown_link_sessions(
                        router_ctx,
                        &identity_ref,
                        &members,
                        "manager-link-disabled",
                    )
                    .await;
                    let _ = sink.send(awc::ws::Message::Close(None)).await;
                    break;
                }

                // Tear down and let the outer loop dial immediately when URL, token,
                // enable toggle, or transport-security policy changes for this link.
                _ = wait_for_outbound_reconfigure(
                    &settings,
                    remote_access_central_link,
                    &signaling_url,
                    &auth_token,
                    require_secure_signaling,
                    &mut outbound_changes,
                ) => {
                    teardown_for_outbound_reconfigure(
                        router_ctx,
                        manager_credential_link.as_ref(),
                        &identity_ref,
                        remote_access_central_link,
                        &signaling_url,
                    )
                    .await;
                    let _ = sink.send(awc::ws::Message::Close(None)).await;
                    loop_outcome = Some(ProxyConnectionOutcome::Reconfigured);
                    break;
                }
            }
        }
    }

    for cancel in exec_pty_carriers.remove_link(pty_link_id) {
        super::cancel_pty_worker(&router_ctx.worker_mgr, cancel).await;
    }

    info!(
        "[Proxy] Connection to {} ended",
        redact_token_in_url(&signaling_url)
    );
    if let Some(outcome) = loop_outcome {
        return Ok(outcome);
    }
    Ok(if credential_expired {
        ProxyConnectionOutcome::CredentialExpired
    } else {
        ProxyConnectionOutcome::Closed
    })
}

/// The registration values the central host holds for one connection: the
/// limits and capabilities the model schema and plan sealer read, and whether
/// the connection may carry owner secret values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RegistrationMetadata {
    ai_command_runtime_ms: u32,
    exec_pty: crate::worker::exec_pty::ExecPtyCapabilities,
    ai_agent: desk_agent_protocol::ai_agent::AiAgentSettings,
    pub(super) receives_secrets: bool,
}

impl RegistrationMetadata {
    /// The values the current settings give a connection dialed to `dialed`.
    pub(super) fn current(
        settings: &crate::model::settings::Settings,
        dialed: std::net::IpAddr,
        scheme_is_tls: bool,
    ) -> Self {
        Self {
            ai_command_runtime_ms: settings
                .ai_policy
                .max_command_runtime_seconds()
                .saturating_mul(1_000),
            exec_pty: crate::worker::exec_pty::effective_capabilities(&settings.ai_policy),
            ai_agent: settings.ai_agent,
            receives_secrets: crate::transport_guard::receives_secrets(
                dialed,
                scheme_is_tls,
                settings.ai_policy.allow_secrets_over_lan_plain_ws,
            ),
        }
    }

    /// Write these values into the registration `peer` reports.
    fn apply(&self, peer: &mut SignalingPeer) {
        if let Some(server) = peer.server.as_mut() {
            server.exec_capabilities.exec_pty = self.exec_pty.exec_pty;
            server.exec_capabilities.exec_pty_elevation = self.exec_pty.exec_pty_elevation;
            server.exec_capabilities.max_ai_command_runtime_ms = Some(self.ai_command_runtime_ms);
            server.exec_capabilities.receives_secrets = self.receives_secrets;
            server.ai_agent_settings = self.ai_agent;
        }
    }
}

/// Resolve when the registration should be compared again: on the periodic
/// tick, or at once when a commit moved the AI execution policy.
pub(super) async fn registration_recheck(
    tick: &mut tokio::time::Interval,
    ai_policy_changes: &mut watch::Receiver<()>,
) {
    tokio::select! {
        _ = tick.tick() => {}
        Ok(()) = ai_policy_changes.changed() => {}
    }
}

/// The host and port a cleaned signaling URL dials; `ws` and `wss` default to
/// 80 and 443.
pub(super) fn dial_host_and_port(url: &str) -> Result<(String, u16), String> {
    let parsed = url::Url::parse(url).map_err(|_| "invalid signaling url".to_string())?;
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "signaling url has no host".to_string())?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| "signaling url has no port".to_string())?;
    Ok((host.to_string(), port))
}

/// Try each candidate address in order until one attempt connects. Every
/// attempt fixes its own address and registers the metadata the current
/// settings give that address, so a fallback to the next candidate registers
/// that candidate's own secret declaration.
pub(super) async fn dial_first_candidate<T, F, Fut>(
    settings: &SharedSettings,
    candidates: &[std::net::SocketAddr],
    scheme_is_tls: bool,
    mut attempt: F,
) -> Option<(T, std::net::SocketAddr, RegistrationMetadata)>
where
    F: FnMut(std::net::SocketAddr, RegistrationMetadata) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    for &addr in candidates {
        let registration = {
            let settings = settings.read().await;
            RegistrationMetadata::current(&settings, addr.ip(), scheme_is_tls)
        };
        match attempt(addr, registration).await {
            Ok(connected) => return Some((connected, addr, registration)),
            Err(error) => debug!("[Proxy] dial attempt failed: {error}"),
        }
    }
    None
}
