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

#[allow(clippy::too_many_arguments)]
pub(super) async fn maintain_proxy_connection(
    settings: web::Data<SharedSettings>,
    router_ctx: &RouterContext,
    signaling_url: String,
    auth_token: String,
    mut outbound_rx: broadcast::Receiver<String>,
    // True only on the manager link (`remote_mgr_handle`); a fatal device-quota
    // `Error` then stops auto-reconnect. Never set for the local loopback or the
    // remote-signaling link.
    fatal_quota_reject_enabled: bool,
    // Records the fatal rejection for the host UI when the link is the manager link.
    manager_link_state: Option<Arc<ManagerLinkState>>,
    // Set only for the manager and support upstreams. When present, the current
    // connection is torn down the moment the shared `ManagerLinkGate` flips to
    // `false` (the host disabling the manager connection at runtime). `None` for
    // the local loopback and the remote-signaling link, which the manager toggle
    // does not govern.
    mut manager_link_enabled_rx: Option<watch::Receiver<bool>>,
    // Candidate kind used to elect exactly one authoritative mirror dynamically:
    // manager > configured remote signal > embedded local signal.
    remote_access_central_link: RemoteAccessCentralLink,
    credential_scopes: &crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry,
    exec_pty_carriers: Arc<crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry>,
) -> Result<ProxyConnectionOutcome, Box<dyn std::error::Error>> {
    let display_name = {
        let s = settings.read().await;
        s.desk.display_name.clone()
    };
    let display_name = display_name.or_else(sysinfo::System::host_name);

    let client_id = {
        let s = settings.read().await;
        s.system.get_client_id().map_err(|e| format!("{e}"))?
    };

    // Whether the host refuses a plaintext dial to a *public* signaling / manager
    // address. Loopback / private / LAN targets (the local loopback link, a
    // self-hosted server on a LAN) stay reachable over plaintext regardless; only
    // an internet-routable plaintext target is refused when this is on.
    let require_secure_signaling = {
        let s = settings.read().await;
        s.system.require_secure_signaling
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

    let mut root_store = RootCertStore::empty();
    for cert in load_native_certs().expect("could not load platform certs") {
        root_store.add(cert).unwrap();
    }
    let tls_config = Arc::new(
        ClientConfig::builder()
            .with_root_certificates(Arc::new(root_store))
            .with_no_client_auth(),
    );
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
                let (_resp, framed) = client
                    .ws(&connect_url)
                    .connect()
                    .await
                    .map_err(|_| "WebSocket connect failed".to_string())?;
                Ok(framed)
            }
        },
    )
    .await;
    let Some((framed, dialed_addr, advertised_registration)) = dialed else {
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
    let (pty_binary_tx, mut pty_binary_rx) =
        tokio::sync::mpsc::channel(crate::daemon::exec_pty_carrier::CARRIER_OUTPUT_QUEUE_CAP);
    let recovery_lane = match remote_access_central_link {
        RemoteAccessCentralLink::Manager => "manager",
        RemoteAccessCentralLink::RemoteSignal => "remote-signal",
        RemoteAccessCentralLink::Local => "local-signal",
        RemoteAccessCentralLink::None => "untrusted",
    };
    // Replies meant for this connection alone (see `RouterContext::connection_tx`).
    let (connection_tx, mut connection_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let effective_router_ctx = RouterContext {
        connection_tx: Some(connection_tx),
        file_recovery_authority: crate::daemon::file_recovery_authority::bind(
            recovery_lane,
            &url_clean,
            &auth_token,
        ),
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
    if let Some(state) = manager_link_state.as_ref() {
        state.clear().await;
    }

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
    let mut remote_access_commands = if remote_access_central_link != RemoteAccessCentralLink::None
    {
        router_ctx
            .host_control_hub
            .remote_access_coordinator()
            .map(|coordinator| coordinator.subscribe_central_commands())
    } else {
        None
    };

    // Close a race where the manager link is disabled after `connect()` but
    // before this read loop parks on the gate: read the current value first and
    // bail out immediately if the link should no longer be up.
    if let Some(rx) = manager_link_enabled_rx.as_ref()
        && !*rx.borrow()
    {
        info!(
            "[Proxy] Manager link disabled; closing {}",
            redact_token_in_url(&signaling_url)
        );
        let _ = sink.send(awc::ws::Message::Close(None)).await;
        return Ok(ProxyConnectionOutcome::Closed);
    }

    let mut credential_expired = false;
    loop {
        tokio::select! {
            ws_msg = stream.next() => {
                match ws_msg {
                    Some(Ok(frame)) => {
                        match frame {
                            awc::ws::Frame::Text(text) => {
                                let text_str = match std::str::from_utf8(&text) {
                                    Ok(s) => s.to_string(),
                                    Err(e) => {
                                        error!("[Proxy] Invalid UTF-8 from WS: {e}");
                                        continue;
                                    }
                                };
                                if let Some(link) = manager_credential_link.as_ref()
                                    && let Ok(model) =
                                        serde_json::from_str::<SignalingModel>(&text_str)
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
                                                == DeskErrorCode::MANAGER_CREDENTIAL_SUSPENDED.code())
                                    {
                                        let suspended = response.error_code
                                            == DeskErrorCode::MANAGER_CREDENTIAL_SUSPENDED.code();
                                        let scope_state = if suspended {
                                            crate::daemon::manager_credential_scope::CredentialScopeState::Suspended
                                        } else {
                                            crate::daemon::manager_credential_scope::CredentialScopeState::Revoked
                                        };
                                        let members = link.invalidate(scope_state).await;
                                        teardown_manager_members(
                                            router_ctx,
                                            &members,
                                            if suspended {
                                                "manager-credential-suspended"
                                            } else {
                                                "manager-credential-revoked"
                                            },
                                        )
                                        .await;
                                        let message = response.message.clone().unwrap_or_else(|| {
                                            if suspended {
                                                "Manager credential is temporarily suspended"
                                            } else {
                                                "Manager credential is no longer valid"
                                            }
                                            .to_string()
                                        });
                                        if let Some(state) = manager_link_state.as_ref() {
                                            state
                                                .record_fatal(response.error_code, message.clone())
                                                .await;
                                        }
                                        let _ = sink.send(awc::ws::Message::Close(None)).await;
                                        return if suspended {
                                            Ok(ProxyConnectionOutcome::CredentialSuspended {
                                                error_code: response.error_code,
                                                message,
                                            })
                                        } else {
                                            Ok(ProxyConnectionOutcome::FatalReject {
                                                error_code: response.error_code,
                                                message,
                                            })
                                        };
                                    }
                                }
                                if remote_access_link_is_primary(
                                    &settings,
                                    remote_access_central_link,
                                )
                                .await
                                    && consume_remote_access_ack(
                                        &text_str,
                                        &router_ctx.host_control_hub,
                                    )
                                    .await
                                {
                                    continue;
                                }
                                match handle_inbound_signaling_text(
                                    text_str,
                                    router_ctx,
                                    fatal_quota_reject_enabled,
                                )
                                .await
                                {
                                    InboundOutcome::Continue => {}
                                    InboundOutcome::FatalReject { error_code, message } => {
                                        warn!(
                                            "[Proxy] Manager rejected registration (code {error_code}); stopping auto-reconnect until manual retry"
                                        );
                                        if let Some(state) = manager_link_state.as_ref() {
                                            state.record_fatal(error_code, message.clone()).await;
                                        }
                                        let _ = sink.send(awc::ws::Message::Close(None)).await;
                                        return Ok(ProxyConnectionOutcome::FatalReject {
                                            error_code,
                                            message,
                                        });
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

            outbound = outbound_rx.recv() => {
                match outbound {
                    Ok(msg) => {
                        #[cfg(target_os = "linux")]
                        if !router_ctx.worker_mgr.turn_query_allowed_on(&msg, router_ctx.file_recovery_authority.as_deref()) {
                            continue;
                        }
                        if let Err(e) = sink.send(awc::ws::Message::Text(msg.into())).await {
                            error!("[Proxy] WS send error: {e}");
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("[Proxy] Outbound channel lagged by {n} messages");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        info!("[Proxy] Outbound broadcast channel closed");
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

            command = receive_remote_access_command(&mut remote_access_commands), if remote_access_central_link != RemoteAccessCentralLink::None => {
                if remote_access_link_is_primary(&settings, remote_access_central_link).await
                    && let Some(command) = command
                    && let Err(error) = sink.send(awc::ws::Message::Text(command.into())).await
                {
                    error!("[remote-access] peer eviction send failed: {error}");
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

            // Manager / support upstreams only: tear the connection down when the
            // host disables the manager link at runtime. `None` links resolve a
            // never-completing future, so this branch is inert for them.
            _ = wait_manager_link_disabled(&mut manager_link_enabled_rx) => {
                info!(
            "[Proxy] Manager link disabled; closing {}",
            redact_token_in_url(&signaling_url)
        );
                let _ = sink.send(awc::ws::Message::Close(None)).await;
                break;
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
                .max_command_runtime_seconds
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
