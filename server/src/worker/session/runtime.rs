use super::*;

impl WorkerSession {
    /// Transport-agnostic main loop. Used by both:
    ///
    /// - the named-pipe / Unix-socket path (after Ready/Init handshake on the
    ///   raw byte stream); and
    /// - the in-process portable path where daemon and worker share
    ///   one process and transports are tokio mpsc channels — no byte
    ///   serialization, no handshake required because the caller just hands
    ///   the [`WorkerInitPayload`] directly.
    ///
    /// All worker-side dispatchers (input / clipboard / file-transfer /
    /// whiteboard / media producer / heartbeat) talk to the daemon through
    /// an internal `mpsc::UnboundedSender<WorkerToService>` — an event
    /// forwarder task drains that mpsc and pushes onto the supplied
    /// [`EventSender`]. This keeps the dispatchers transport-oblivious and
    /// preserves the property that one slow handler (e.g. an awaited
    /// approval prompt) cannot stall heartbeats / IDR write-throughs.
    ///
    /// `shared_hub` is the in-process bypass for the host-control hub. When
    /// `Some`, the supplied hub is used directly (portable mode where
    /// daemon and worker share the same `Arc<HostControlHub>`); when `None`
    /// the worker constructs its own hub from `init_payload.host_upstream_url`
    /// (named-pipe daemon mode — Forwarder bridges via ws back to the
    /// daemon's aggregator).
    #[allow(
        clippy::too_many_arguments,
        reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
    )]
    pub async fn run_with_transports(
        &self,
        init_payload: WorkerInitPayload,
        event_rx: Box<dyn EventReceiver<ServiceToWorker>>,
        event_tx: Arc<dyn EventSender<WorkerToService>>,
        media_sender: Option<Arc<dyn MediaSender>>,
        file_sender: Arc<dyn EventSender<FileTransferPayload>>,
        mut file_receiver: Box<dyn EventReceiver<FileTransferPayload>>,
        shared_hub: Option<Arc<HostControlHub>>,
        shared_computer_use_broker: Option<
            Arc<crate::worker::agent::computer_use_broker::ComputerUseBroker>,
        >,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let worker_profile = init_payload
            .worker_identity
            .as_ref()
            .map_or(WorkerProfile::SessionUser, |identity| identity.profile);
        let (exec_session_target_id, exec_registration_generation, exec_worker_incarnation) =
            init_payload.worker_identity.as_ref().map_or_else(
                || (init_payload.session_id.clone(), 0, 0),
                |identity| {
                    (
                        identity.key.session.platform_session_id.clone(),
                        identity.key.session.session_generation,
                        identity.incarnation,
                    )
                },
            );
        // Legacy/in-process workers have no keyed identity and remain active
        // under the single-worker adapter. Every keyed resident starts in
        // standby and must receive an epoch-fenced activation from the daemon.
        let mut interactive_route_active = init_payload.worker_identity.is_none();
        let settings = match serde_json::from_str::<Settings>(&init_payload.config_json) {
            Ok(mut s) => {
                #[cfg(windows)]
                crate::worker::exec_sandbox::set_idle_minutes(
                    s.ai_policy.windows_sandbox_label_idle_minutes(),
                );
                // Args is #[serde(skip)] so it defaults to Args::default() after
                // deserialization. SessionWorker always acts as a pure desk server,
                // so set the mode explicitly to satisfy DeskServer-specific checks
                // (e.g. TURN ICE server inclusion in signaling.rs).
                s.args.startup_mode = StartupMode::DeskServer;
                s
            }
            Err(e) => {
                error!("Failed to parse config from Init payload: {}", e);
                let err_msg = WorkerToService::Error(desk_ipc_protocol::message::ErrorPayload {
                    code: -1,
                    message: format!("Failed to parse config: {}", e),
                    recoverable: false,
                    connection_id: None,
                });
                let _ = event_tx.send(err_msg).await;
                return Err(Box::new(e));
            }
        };
        let worker_log_dir = init_payload
            .log_dir
            .as_deref()
            .map(std::path::PathBuf::from);
        // Command snapshots never cover this worker's own log directory.
        let snapshot_log_dir = worker_log_dir.clone();
        let worker_data_dir = init_payload
            .data_dir
            .as_deref()
            .map(std::path::PathBuf::from);
        #[cfg(windows)]
        let worker_data_dir = if worker_profile == WorkerProfile::SessionUser
            && shared_computer_use_broker.is_none()
        {
            if let Some(configured) = worker_data_dir {
                match tokio::task::spawn_blocking(move || {
                    super::windows_user_paths::prepare(&configured)
                })
                .await
                {
                    Ok(Ok(path)) => Some(path),
                    _ => {
                        warn!(
                            "Private user-worker storage is unavailable; user data capabilities remain unavailable"
                        );
                        None
                    }
                }
            } else {
                None
            }
        } else {
            worker_data_dir
        };
        #[cfg(unix)]
        let worker_data_dir = match worker_data_dir {
            Some(configured) if worker_profile == WorkerProfile::SessionUser => {
                match tokio::task::spawn_blocking(move || {
                    super::unix_user_paths::prepare(&configured).map(|()| configured)
                })
                .await
                {
                    Ok(Ok(path)) => Some(path),
                    _ => {
                        warn!(
                            "Private user-worker storage is unavailable; user data capabilities remain unavailable"
                        );
                        None
                    }
                }
            }
            other => other,
        };

        let worker_locale = settings
            .system
            .locale
            .as_deref()
            .unwrap_or(crate::locale::DEFAULT_LOCALE);
        if let Err(error) = crate::locale::set_global_locale(worker_locale) {
            warn!(
                "Worker Init contained invalid locale {worker_locale:?}: {error}; using {}",
                crate::locale::DEFAULT_LOCALE
            );
            let _ = crate::locale::set_global_locale(crate::locale::DEFAULT_LOCALE);
        }
        // The worker's copy of the remote-access security policy. The daemon
        // publishes to it; nothing here writes the policy back. The separate
        // Computer Use settings below are a startup copy of a device-local
        // fail-closed ceiling and are consulted only to narrow observation;
        // signaling cannot widen or persist them.
        let policy_mirror = Arc::new(PolicyMirror::new(PolicySnapshot::new(
            settings.security.clone(),
        )));
        let shared_settings = Arc::new(SharedSettings::from(settings));
        let shared_settings_data = web::Data::from(shared_settings.clone());
        // One broker per worker lifetime: its incarnation and ObjectRef store
        // must survive individual read requests and reset on worker respawn.
        let owns_computer_use_broker = shared_computer_use_broker.is_none();
        let computer_use_broker = shared_computer_use_broker.unwrap_or_else(|| {
            Arc::new(crate::worker::agent::computer_use_broker::ComputerUseBroker::new())
        });
        #[cfg(target_os = "linux")]
        let computer_use_desktop_monitor =
            (worker_profile == WorkerProfile::SessionUser).then(|| {
                crate::worker::agent::linux_desktop::DesktopMonitor::start(&computer_use_broker)
            });
        #[cfg(target_os = "linux")]
        let mut linux_input_endpoint = computer_use_desktop_monitor.as_ref().and_then(|monitor| {
            match crate::worker::agent::linux_desktop::local_control::Endpoint::start(
                computer_use_broker.clone(),
                monitor.owner_lease(),
            ) {
                Ok(endpoint) => Some(endpoint),
                Err(error) => {
                    log::warn!("Local AI input control unavailable: {error}");
                    None
                }
            }
        });
        #[cfg(any(windows, target_os = "linux"))]
        {
            let root = worker_data_dir.clone();
            let session_user = worker_profile == WorkerProfile::SessionUser;
            let ready = tokio::task::spawn_blocking(move || {
                session_user
                    && crate::file_recovery_service::platform_user::current().is_ok()
                    && root
                        .as_deref()
                        .is_some_and(|path| desk_file_recovery::Vault::open(path).is_ok())
            })
            .await
            .unwrap_or(false);
            computer_use_broker.set_file_recovery_ready(ready);
        }
        if worker_profile == WorkerProfile::SessionUser {
            crate::worker::agent::file_reference_store::configure_durable_artifact_store(
                worker_data_dir.as_deref(),
            );
            crate::worker::agent::file_reference_store::reset_worker_incarnation();
            crate::worker::agent::terminal_reference_store::reset_worker_incarnation();
        }
        // Portable/DeskServer mode passes a broker whose extension bridge is
        // already owned by the host process. A ServiceDaemon worker is a
        // separate interactive-user process and owns its broker, so it must
        // also own the bridge. Replacing the worker closes the old IPC socket;
        // the MV3 service worker reconnects to the new bridge and receives a
        // fresh connection revision, invalidating every old page/surface ref.
        if owns_computer_use_broker && worker_profile == WorkerProfile::SessionUser {
            let browser_device_id = shared_settings
                .read()
                .await
                .system
                .get_client_id()
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            computer_use_broker.start_browser_extension_bridge(
                browser_device_id,
                init_payload.os_session_id.to_string(),
            );
        }
        // The input-ownership monitor runs only inside input windows that
        // approved Computer Use reads and actions open, and only while the
        // local policy has a capability that uses it. The session worker owns
        // it, the broker hands its window to reads, and the policy applier
        // allows or forbids it.
        #[cfg(any(windows, target_os = "macos"))]
        let computer_use_input_monitor = if worker_profile == WorkerProfile::SessionUser {
            let allowed = shared_settings
                .read()
                .await
                .computer_use
                .input_monitor_wanted();
            let control = crate::worker::agent::input_monitor_control::InputMonitorControl::spawn(
                crate::worker::agent::input_monitor_control::PlatformInputMonitor::new(
                    &computer_use_broker,
                ),
                computer_use_broker.clone(),
                allowed,
            );
            computer_use_broker.install_input_window(Some(control.window()));
            Some(control)
        } else {
            None
        };
        #[cfg(any(windows, target_os = "macos"))]
        let input_monitor_window = computer_use_input_monitor
            .as_ref()
            .map(|control| control.window());
        #[cfg(not(any(windows, target_os = "macos")))]
        let input_monitor_window: Option<
            crate::worker::agent::input_monitor_control::InputWindow,
        > = None;

        #[cfg(target_os = "linux")]
        let portal_startup_restore = computer_use_broker.claim_portal_startup_restore();
        #[cfg(target_os = "linux")]
        let (portal_broker, portal_unavailable_snapshot) = if detect_linux_display_environment()
            .active_server()
            == LinuxDisplayServer::Wayland
        {
            let backend = Arc::new(desk_wayland_portal::XdgPortalBackend::new(
                "com.lcxbox.agent-desk",
            ));
            match desk_wayland_portal::WaylandPortalBroker::new(
                backend,
                desk_wayland_portal::RestoreTokenStore::for_current_user("com.lcxbox.agent-desk"),
            )
            .await
            {
                Ok(broker) => {
                    if portal_startup_restore
                        && let Err(error) = broker.restore_if_available().await
                    {
                        warn!("Could not start Wayland Portal authorization restore: {error}");
                    }
                    (Some(broker), None)
                }
                Err(error) => {
                    warn!("Wayland Portal broker unavailable: {error}");
                    (
                        None,
                        Some(desk_wayland_portal::PortalSnapshot::unsupported(
                            error.user_reason(),
                        )),
                    )
                }
            }
        } else {
            (None, None)
        };
        #[cfg(target_os = "linux")]
        computer_use_broker.set_portal(portal_broker.clone());
        let remote_access_locked = Arc::new(AtomicBool::new(init_payload.remote_access_locked));
        let remote_access_state_version =
            Arc::new(AtomicU64::new(init_payload.remote_access_state_version));

        // Telemetry init policy:
        //
        // - Named-pipe SessionWorker mode: the worker is a separate OS process
        //   spawned via `CreateProcessAsUserW`; it must install its own global
        //   tracing subscriber so log events / OTLP spans flow correctly.
        // - In-process portable / DeskServer mode: the host process
        //   (`crate::run`) already called `init_telemetry`, which sets the
        //   single per-process global default subscriber. A second
        //   `init_telemetry` here would panic with `SetGlobalDefaultError`.
        //
        // `shared_hub.is_some()` is the canonical in-process indicator (see
        // the host-control hub branch immediately below), so we reuse it.
        let _guard = if should_init_worker_telemetry(shared_hub.is_some()) {
            let log_dir = worker_log_dir.ok_or(
                "WorkerInit lacked log_dir in out-of-process mode; daemon must provide it",
            )?;
            crate::telemetry::init_telemetry_with_log_dir(
                shared_settings.clone(),
                &StartupMode::SessionWorker,
                log_dir,
            )
            .await?
        } else {
            info!(
                "In-process worker: skipping telemetry init (host process already installed global subscriber)"
            );
            None
        };

        let (desk_tx, mut desk_rx) = mpsc::unbounded_channel::<DeskSessionMessage>();
        let session_sender = DeskSessionSender {
            sender: desk_tx.clone(),
        };

        // Build the host-control hub. In named-pipe daemon mode the daemon
        // supplied a `host_upstream_url` so we run as a Forwarder and bridge
        // approval / private-screen / whiteboard traffic over ws back to the
        // daemon's aggregator. In portable mode the caller hands us the
        // daemon's hub directly via `shared_hub` — no ws, no extra task,
        // both ends share the same `Arc`. Standalone / test runs (no
        // upstream and no shared hub) fall back to a Local hub whose
        // approvals deny-fast.
        // Portable / in-process mode is identified by the caller passing a
        // pre-built `shared_hub` (mirrors `should_init_worker_telemetry`).
        // We latch the bool here because `shared_hub` is consumed by the
        // match arms below.
        let is_inprocess_worker = shared_hub.is_some();
        // A daemon-launched worker serves the input desktop the daemon routes
        // to it, which may not be the desktop it started on: the session
        // worker follows the user's openable desktops (a screen saver), the
        // restricted worker injects only into the secure desktop.
        #[cfg(target_os = "windows")]
        if !is_inprocess_worker {
            use desk_input_injection::windows_event::{
                InputDesktopPolicy, set_input_desktop_policy,
            };
            if worker_profile == WorkerProfile::RestrictedDesktop {
                desk_capture_engine::image_capture::capture_desktop::restrict_capture_to_desktop(
                    "Winlogon",
                );
            }
            set_input_desktop_policy(if worker_profile == WorkerProfile::RestrictedDesktop {
                InputDesktopPolicy::SecureDesktopOnly
            } else {
                InputDesktopPolicy::AnyOpenable
            });
        }
        let host_control_hub = match shared_hub {
            Some(h) => {
                info!("Using shared host-control hub (in-process portable mode)");
                h
            }
            None => {
                let (hub, upstream_spec) = build_hub_from_init(&init_payload);
                match upstream_spec {
                    Some((upstream, url, token)) => {
                        spawn_upstream_ws_task(upstream, url, token);
                    }
                    None => {
                        warn!(
                            "Init payload missing host_upstream_url and no shared hub; \
                             falling back to Local hub (approvals will deny-fast)."
                        );
                    }
                }
                hub
            }
        };
        #[cfg(target_os = "linux")]
        if let Some(endpoint) = linux_input_endpoint.as_mut() {
            endpoint.publish(host_control_hub.clone());
        }

        // Outbound IPC: dispatchers and the main loop send into an unbounded
        // mpsc; an event-forwarder task drains that mpsc and pushes onto the
        // supplied `EventSender`. Decoupling lets a long-running handler
        // (e.g. `request_approval` awaiting a Tauri dialog) coexist with the
        // heartbeat tick without starving the writer side. The forwarder is
        // joined at shutdown so the in-process transport's mpsc capacity is
        // fully drained before the test/runtime moves on.
        let (writer_tx, writer_rx) = mpsc::unbounded_channel::<WorkerToService>();
        #[cfg(target_os = "linux")]
        let linux_turn_monitor = (worker_profile == WorkerProfile::SessionUser).then(|| {
            crate::worker::agent::linux_desktop::turn_monitor::TurnMonitor::start(
                computer_use_broker.clone(),
                writer_tx.clone(),
            )
        });
        #[cfg(target_os = "linux")]
        if !is_inprocess_worker && let Some(endpoint) = linux_input_endpoint.as_mut() {
            endpoint.announce_worker(writer_tx.clone());
        }
        let file_recovery_quota = super::file_recovery_quota::QuotaClient::new(writer_tx.clone());
        // A session-user resident worker of the ServiceDaemon runs on the
        // user's elevated token and asks the daemon to start the ordinary-user
        // application host. Its process serves only this worker.
        #[cfg(windows)]
        if init_payload.worker_identity.is_some() && worker_profile == WorkerProfile::SessionUser {
            crate::windows_application_host::install_service_host_starter(writer_tx.clone());
        }
        // Held for the worker's lifetime: the executor lock tells other workers
        // that this one's pending command snapshots are still running.
        let (exec_snapshots, exec_sandbox) = {
            let user_session = worker_profile == WorkerProfile::SessionUser;
            let data_root = worker_data_dir.clone();
            let quota = file_recovery_quota.clone();
            let product: Vec<std::path::PathBuf> = worker_data_dir
                .iter()
                .chain(snapshot_log_dir.iter())
                .cloned()
                .collect();
            tokio::task::spawn_blocking(move || {
                let protected =
                    crate::worker::exec_snapshot::ProtectedRoots::current(product.iter().cloned());
                // Per-execution sandbox temporary directories live in the
                // worker's private data directory, which is the user's own
                // storage for every user-session worker (a Linux ServiceDaemon
                // worker uses `$XDG_DATA_HOME/lcxbox-agent-desk`).
                let sandbox = crate::worker::exec_sandbox::ExecSandbox::start(
                    data_root.clone(),
                    protected.clone(),
                    crate::worker::exec_sandbox::read_protected_directories(product),
                );
                let snapshots = crate::worker::exec_snapshot::ExecSnapshots::start(
                    user_session,
                    data_root,
                    quota,
                    protected,
                );
                (snapshots, Arc::new(sandbox))
            })
            .await
            .unwrap_or_else(|_| {
                (
                    crate::worker::exec_snapshot::ExecSnapshots::unavailable(),
                    Arc::new(crate::worker::exec_sandbox::ExecSandbox::start(
                        None,
                        Default::default(),
                        Vec::new(),
                    )),
                )
            })
        };
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let file_recovery_maintenance = if worker_profile == WorkerProfile::SessionUser {
            worker_data_dir
                .clone()
                .map(|root| super::file_recovery::start(root, file_recovery_quota.clone()))
        } else {
            None
        };

        let (writer_shutdown, writer_shutdown_rx) = tokio::sync::oneshot::channel();
        let writer_task = spawn_profiled_event_forwarder_task(
            writer_rx,
            Arc::clone(&event_tx),
            worker_profile,
            Some(writer_shutdown_rx),
        );
        let computer_use_readiness_task = (worker_profile == WorkerProfile::SessionUser).then(|| {
            let readiness_writer = writer_tx.clone();
            let readiness_broker = computer_use_broker.clone();
            let readiness_settings = shared_settings.clone();
            tokio::spawn(async move {
                let mut first_report = true;
                let mut tick = tokio::time::interval(Duration::from_secs(25));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_started = std::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = tick.tick() => {},
                        _ = readiness_broker.wait_for_readiness_change() => {},
                    }
                    let started = std::time::Instant::now();
                    let gap = started.duration_since(last_started);
                    if gap > Duration::from_secs(35) {
                        warn!("Computer Use readiness refresh delayed: gap_ms={}", gap.as_millis());
                    }
                    last_started = started;
                    let settings = readiness_settings.read().await;
                    let ceiling = settings.computer_use.clone();
                    let allow_screen = settings.collection_policy.allow_screen;
                    let display_selected = !settings.desk.video_device_name.trim().is_empty();
                    drop(settings);
                    let broker = readiness_broker.clone();
                    let readiness = match tokio::task::spawn_blocking(move || {
                        broker.readiness(&ceiling, allow_screen, display_selected)
                    })
                    .await
                    {
                        Ok(readiness) => readiness,
                        Err(error) => {
                            warn!("Computer Use readiness refresh failed to join: {error}");
                            continue;
                        }
                    };
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_secs(10) {
                        warn!("Computer Use readiness collection slow: revision={}, elapsed_ms={}, observed_at={}, expires_at={}", readiness.revision, elapsed.as_millis(), readiness.observed_at, readiness.expires_at);
                    }
                    if first_report {
                        let ready_capabilities = readiness
                            .capabilities
                            .iter()
                            .filter(|entry| entry.ready)
                            .count();
                        info!(
                            "Computer Use readiness initialized: incarnation={}, revision={}, local_ceiling_revision={}, ready_capabilities={}/{}",
                            readiness.interactive_session_incarnation,
                            readiness.revision,
                            readiness.local_ceiling_revision,
                            ready_capabilities,
                            readiness.capabilities.len(),
                        );
                        first_report = false;
                    }
                    if readiness_writer
                        .send(WorkerToService::ComputerUseReadinessUpdated(
                            ComputerUseReadinessPayload { readiness },
                        ))
                        .is_err()
                    {
                        warn!("Computer Use readiness report failed: worker event channel closed");
                        return;
                    }
                }
            })
        });

        #[cfg(target_os = "linux")]
        let portal_status_task = if let Some(broker) = portal_broker.as_ref() {
            let mut snapshots = broker.subscribe();
            let portal_writer = writer_tx.clone();
            let capture_broker = computer_use_broker.clone();
            let initial = snapshots.borrow().clone();
            let _ = portal_writer.send(WorkerToService::WaylandPortalStatus(
                desk_ipc_protocol::message::WaylandPortalStatusPayload { snapshot: initial },
            ));
            Some(tokio::spawn(async move {
                while snapshots.changed().await.is_ok() {
                    let snapshot = snapshots.borrow_and_update().clone();
                    capture_broker.clear_wayland_frame();
                    if portal_writer
                        .send(WorkerToService::WaylandPortalStatus(
                            desk_ipc_protocol::message::WaylandPortalStatusPayload { snapshot },
                        ))
                        .is_err()
                    {
                        return;
                    }
                }
            }))
        } else {
            if let Some(snapshot) = portal_unavailable_snapshot {
                let _ = writer_tx.send(WorkerToService::WaylandPortalStatus(
                    desk_ipc_protocol::message::WaylandPortalStatusPayload { snapshot },
                ));
            }
            None
        };

        // What every permission gate in this worker reads: the mirror the daemon
        // publishes to, with remembered answers travelling back on the same
        // event lane everything else uses.
        let policy = PolicyAccess::mirrored(Arc::clone(&policy_mirror), writer_tx.clone());

        // Build the media producer when the caller supplied a media
        // transport. In named-pipe mode this is the secondary pipe; in
        // in-process mode it's an mpsc-backed `MediaSender`. Either way the
        // producer's policy is identical (drop-on-backpressure for P-frames,
        // 500 ms timeout for I-frames).
        let media_producer: Option<Arc<MediaProducer>> = match media_sender {
            Some(sender) => {
                let desk_settings = shared_settings.read().await.desk.clone();
                {
                    #[cfg(target_os = "linux")]
                    {
                        match portal_broker.clone() {
                            Some(broker) => Some(Arc::new(MediaProducer::new_with_portal(
                                desk_settings,
                                sender,
                                writer_tx.clone(),
                                broker,
                            ))),
                            None => Some(Arc::new(MediaProducer::new(
                                desk_settings,
                                sender,
                                writer_tx.clone(),
                            ))),
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        Some(Arc::new(MediaProducer::new(
                            desk_settings,
                            sender,
                            writer_tx.clone(),
                        )))
                    }
                }
            }
            None => None,
        };
        let capability_desktop_name = init_payload.desktop_name.clone();
        let capability_has_tauri = init_payload.host_upstream_url.is_some();
        let mut capabilities = tokio::task::spawn_blocking(move || {
            MediaProducer::build_capabilities(
                capability_desktop_name.as_deref(),
                capability_has_tauri,
            )
        })
        .await?;
        if worker_profile == WorkerProfile::RestrictedDesktop {
            capabilities.audio_codecs.clear();
            capabilities.audio_encoders.clear();
            capabilities.audio_device_list.clear();
            capabilities.has_tauri = false;
        }
        let (capture_geometry_tx, mut capture_geometry_rx) =
            mpsc::unbounded_channel::<CaptureGeometryReady>();
        // Per-connection input handlers. Constructed once per
        // worker; `start_connection` / `stop_connection` keyed off the
        // same `connection_id` the daemon ships in `StartMedia` /
        // `StopMedia`.
        let input_dispatcher = {
            let desk_settings = shared_settings.read().await.desk.clone();
            {
                #[cfg(target_os = "linux")]
                {
                    Arc::new(InputDispatcher::new_with_portal(
                        desk_settings,
                        portal_broker.clone(),
                    ))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    Arc::new(InputDispatcher::new(desk_settings))
                }
            }
        };
        #[cfg(target_os = "linux")]
        let portal_revocation_task = portal_broker.as_ref().map(|broker| {
            let mut snapshots = broker.subscribe();
            let producer = media_producer.clone();
            let input_dispatcher = Arc::clone(&input_dispatcher);
            tokio::spawn(async move {
                let mut was_screen_ready = snapshots.borrow().admits(false);
                while snapshots.changed().await.is_ok() {
                    let is_screen_ready = snapshots.borrow_and_update().admits(false);
                    if was_screen_ready && !is_screen_ready {
                        let mut connection_ids = input_dispatcher
                            .connection_ids()
                            .into_iter()
                            .collect::<std::collections::HashSet<_>>();
                        if let Some(producer) = producer.as_ref() {
                            connection_ids.extend(producer.stop_all_media());
                        }
                        for connection_id in connection_ids {
                            input_dispatcher.stop_connection_by_id(&connection_id);
                        }
                        warn!(
                            "Wayland Portal session lost; stopped all active media and input pipelines"
                        );
                    }
                    was_screen_ready = is_screen_ready;
                }
            })
        });

        if let Some(producer) = media_producer.as_ref() {
            let geometry_tx = capture_geometry_tx.clone();
            producer.set_geometry_update_handler(Arc::new(
                move |connection_id, generation, rect| {
                    let _ = geometry_tx.send(CaptureGeometryReady {
                        connection_id: connection_id.to_string(),
                        generation,
                        rect,
                    });
                },
            ));
        }
        drop(capture_geometry_tx);
        // Clipboard dispatcher. Construction can fail when
        // the platform host-control helper cannot be initialised
        // (Linux without a clipboard backend, etc.); on failure the
        // worker continues without clipboard sync — the IPC variants
        // log + drop in the main loop instead of dispatching.
        let clipboard_dispatcher: Option<ClipboardDispatcher> =
            if worker_profile == WorkerProfile::RestrictedDesktop {
                None
            } else {
                let desk_settings = shared_settings.read().await.desk.clone();
                match ClipboardDispatcher::new(&desk_settings, writer_tx.clone()) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        warn!("{e}");
                        None
                    }
                }
            };
        // File transfer dispatcher. Session-user workers own the file lane;
        // restricted-desktop workers deliberately do not construct this
        // resource at all. Holds the
        // shared settings + host-control hub so it can run the per-
        // connection `allow_file_transfer` gate (which the daemon-side
        // DC router intentionally passes through; see the bug fix
        // notes in `handle_command`). The dispatcher emits download
        // chunks / control replies onto the dedicated file lane via
        // `file_sender`; daemon-bound traffic never goes through the
        // event lane (`writer_tx`) anymore — that path was retired
        // when fix-2026-05-05 demonstrated the head-of-line risk.
        // Per-connection capability ceilings, registered by the daemon via
        // `SetConnectionCeiling` for redeemed-grant sessions and consumed by the
        // worker-side `meet(ceiling, global)` permission gates (the dispatchers and
        // DeskSession below each take a clone). Owner / unrestricted connections
        // are never registered (missing entry = global-only gating).
        let connection_ceilings = crate::worker::connection_ceiling::ConnectionCeilingStore::new();
        // Connections already bound to this session keep their ceilings
        // across a worker restart: install them before any frame arrives.
        for ceiling in &init_payload.connection_ceilings {
            connection_ceilings
                .set(&ceiling.connection_id, ceiling.ceiling.clone())
                .await;
        }
        // Stop switches for the commands currently running, so a cancel arriving
        // on this loop can reach an execution running in a task of its own.
        let exec_registry = crate::worker::exec_registry::ExecRegistry::new();
        // A loop that is aborted rather than shut down still stops them.
        let _stop_executions = exec_registry.stop_on_drop();
        let (pty_control_tx, _pty_control_task) = exec_registry.spawn_pty_control_lane();
        let file_transfer_dispatcher = (worker_profile == WorkerProfile::SessionUser).then(|| {
            FileTransferDispatcher::new(
                file_sender,
                Arc::clone(&policy),
                Arc::clone(&host_control_hub),
                connection_ceilings.clone(),
                writer_tx.clone(),
            )
        });
        // Whiteboard dispatcher. Spawns a bridge thread to
        // the host_control_hub on construction; reuses the same hub
        // the DeskSession (legacy / portable path) uses so messages
        // flow through a single Tauri overlay manager.
        let whiteboard_dispatcher = (worker_profile == WorkerProfile::SessionUser).then(|| {
            WhiteboardDispatcher::new(
                Arc::clone(&host_control_hub),
                Arc::clone(&policy),
                connection_ceilings.clone(),
            )
        });
        if writer_tx
            .send(WorkerToService::Capabilities(capabilities))
            .is_err()
        {
            error!("IPC writer task died before Capabilities could be sent; exiting");
            return Ok(());
        }

        let mut desk_session = if worker_profile == WorkerProfile::SessionUser {
            Some(
                DeskSession::new(
                    shared_settings_data.clone(),
                    session_sender,
                    CurrentUser::new_admin("worker_node"),
                    host_control_hub,
                    connection_ceilings.clone(),
                    Arc::clone(&policy),
                    writer_tx.clone(),
                )
                .await
                .map_err(|e| format!("Failed to create DeskSession: {}", e))?,
            )
        } else {
            None
        };
        if let Some(session) = desk_session.as_mut() {
            session.file_transfer = file_transfer_dispatcher.clone();
        }

        info!("Worker runtime resources created; entering main loop");

        // Virtual display: platform controller (Windows IDD impl on
        // Windows; NotSupported stub everywhere else) + per-worker
        // state (attached_display + dual StartMedia cache). Owned by
        // the main loop so all mutations are single-threaded.
        let virtual_display_controller: Arc<dyn VirtualDisplayController> =
            Arc::from(desk_virtual_display::controller_provider());
        let mut vd_state = VirtualDisplayState::new();
        // Coordinator + Drop guard for the exclusive-mode pipeline.
        // The guard owns an Arc clone of the layout slot; on session
        // exit (normal or panic) it drives leave_exclusive so the
        // physical displays come back. TerminateProcess skips Drop —
        // that is the path enter_exclusive's missing CDS_UPDATEREGISTRY
        // covers (the registry replays the physical layout on next
        // logon).
        let mut exclusive_coord = crate::worker::virtual_display::ExclusiveCoordinator::new();
        let topology_lock = Arc::new(tokio::sync::Mutex::new(()));
        exclusive_coord.set_topology_lock(Arc::clone(&topology_lock));
        let _exclusive_guard = crate::worker::virtual_display::ExclusiveGuard::new(Arc::clone(
            &vd_state.exclusive_layout,
        ));
        // WGC capture sessions bound via `CreateForMonitor(HMONITOR)`
        // survive the CDS commit at the
        // API level but stop emitting fresh frames after exclusive
        // enter/leave because the IDD's framebuffer mapping moves
        // underneath them. The reconciler posts an
        // `ExclusiveCommitEvent` on this channel after each
        // successful enter or leave so the main loop can run the
        // same `invalidate_capture_key + Stop/Start media` cycle
        // `SetVirtualDisplayMode` already uses for the same reason.
        let (exclusive_commit_tx, mut exclusive_commit_rx) =
            mpsc::unbounded_channel::<crate::worker::virtual_display::ExclusiveCommitEvent>();
        exclusive_coord.set_commit_channel(exclusive_commit_tx);

        // Reader task: drain the inbound `EventReceiver<ServiceToWorker>`
        // and forward into an unbounded mpsc the main loop selects on. A
        // `None` from `recv()` means the transport closed (peer disconnected
        // or in-process channel dropped); the main loop sees that as
        // `Some(None)` on the mpsc and breaks cleanly.
        //
        let (service_msg_tx, mut service_msg_rx) =
            mpsc::unbounded_channel::<Option<ServiceToWorker>>();
        // Computer Use actions parked for a monitor start re-enter the loop here.
        let action_requeue_tx = service_msg_tx.clone();
        let mut cold_start_waits = super::input_window_admission::ColdStartWaits::default();
        spawn_inbound_reader(
            event_rx,
            Arc::clone(&policy_mirror),
            shared_settings.clone(),
            writer_tx.clone(),
            service_msg_tx,
            input_monitor_window,
            file_transfer_dispatcher.clone(),
        );

        // File-lane drain task: hands inbound `FileTransferPayload`
        // frames straight to the dispatcher. Runs independent of the
        // event main loop so a long `serve_download` / `accept_upload`
        // never head-of-line blocks heartbeats or signaling. Awaiting
        // each `dispatcher.handle_command(...)` before reading the next
        // frame is what makes the lane reflect exactly the browser DC
        // arrival order, without an extra hop. Exits on
        // `None` from `recv()` (lane closed → daemon vanished);
        // worker shutdown happens through the event lane so this
        // task is allowed to terminate quietly.
        if let Some(dispatcher) = file_transfer_dispatcher.clone() {
            let remote_access_locked = Arc::clone(&remote_access_locked);
            tokio::spawn(async move {
                while let Some(payload) = file_receiver.recv().await {
                    if remote_access_locked.load(Ordering::Acquire) {
                        warn!("Dropping file-lane command while remote access is locked");
                        continue;
                    }
                    dispatcher.handle_command(payload).await;
                }
                info!("File-lane drain task exiting (peer closed)");
            });
        }

        // Independent heartbeat task: pushes `Heartbeat` to the writer queue
        // every 5 s regardless of what the main loop is doing.
        // active_connections is reported as 0 because the
        // PeerConnections live on the daemon side; the worker has no
        // map to count. The daemon only logs the field at trace level —
        // its watchdog cares about IPC freshness, not the count.
        let heartbeat_task =
            spawn_heartbeat_task(writer_tx.clone(), tokio::time::Duration::from_secs(5));

        // Report the session's input desktop (UAC, lock screen, sign-in
        // screen, screen saver) to the daemon, which routes the interactive
        // desktop from the latest report of each worker. Reports are sent on
        // change, when our route changes and every few seconds.
        //
        // Portable / in-process mode (single process under a user token):
        // the daemon side already no-ops `DesktopChanged` because we
        // can't `CreateProcessAsUserW` ourselves out of session 0 — so
        // running the 1 Hz `OpenInputDesktop` poll just costs CPU and
        // produces a confusing "drift detected" log when UAC fires.
        // Skip the spawn; dropping `desktop_change_tx` immediately
        // closes the channel so the corresponding `select!` arm
        // disables itself and never fires.
        let (desktop_change_tx, mut desktop_change_rx) =
            mpsc::unbounded_channel::<desktop_monitor::DesktopReport>();
        let desktop_report_now = Arc::new(AtomicBool::new(true));
        if is_inprocess_worker {
            info!(
                "Portable mode: skipping desktop_monitor (single-process worker cannot \
                 cross window stations; daemon-side DesktopChanged is a no-op anyway)"
            );
            drop(desktop_change_tx);
        } else {
            desktop_monitor::spawn(desktop_change_tx, desktop_report_now.clone());
        }

        // Display-change watcher: an OS listener (Windows
        // `WM_DISPLAYCHANGE`, Linux RandR) that lets us refresh the
        // per-connection mouse geometry without tearing down the
        // connection. Spawn failure is non-fatal — the worker falls back
        // to refreshing only on explicit IPC triggers
        // (SetVirtualDisplayMode / Attach / Detach). See `display_watcher`
        // module doc.
        let (display_watcher_handle, mut display_change_rx) = match display_watcher::spawn() {
            Ok((w, rx)) => (Some(w), rx),
            Err(e) => {
                warn!(
                    "Display change watcher init failed: {e}. Mouse geometry will only \
                     refresh on explicit triggers (IDD SetMode / Attach / Detach); \
                     user-initiated physical-display resolution changes mid-session will \
                     leave the cursor offset until reconnect."
                );
                // Permanently-silent receiver so the `tokio::select!`
                // arm below safely stays parked.
                let (_dummy_tx, dummy_rx) = mpsc::unbounded_channel();
                (None, dummy_rx)
            }
        };

        loop {
            tokio::select! {
                Some(event) = capture_geometry_rx.recv() => {
                    input_dispatcher.set_connection_geometry_if_current(
                        &event.connection_id,
                        event.generation,
                        event.rect,
                    );
                }
                msg_result = service_msg_rx.recv() => {
                    match msg_result {
                        Some(Some(msg)) => {
                            if !msg.allowed_for_profile(worker_profile) {
                                error!(
                                    "Refusing inbound {:?} for {:?} worker",
                                    std::mem::discriminant(&msg),
                                    worker_profile
                                );
                                continue;
                            }
                            if remote_access_blocks(&remote_access_locked, &msg)
                            {
                                warn!("Dropping worker command while remote access is locked");
                                if let Some(session) = desk_session.as_mut() {
                                    reject_locked_file_write(session, &msg).await;
                                }
                                // Complete every requester-bound dispatch the lock refuses.
                                reject_locked_central_request(&writer_tx, &msg, &mut cold_start_waits);
                                // The daemon reserved a slot and a ledger entry
                                // for a command; answer it as not started so
                                // both are released.
                                reject_locked_exec(&writer_tx, msg);
                                continue;
                            }
                            match msg {
                                ServiceToWorker::Shutdown => {
                                    info!("Received Shutdown command");
                                    // Commands are stopped before the slower
                                    // session teardown, and awaited below.
                                    exec_registry.cancel_all();
                                    if let Some(session) = desk_session.take()
                                        && let Err(e) = session.shutdown().await
                                    {
                                        error!("DeskSession shutdown error: {}", e);
                                    }
                                    break;
                                }
                                ServiceToWorker::Init(_) => {
                                    warn!("Received duplicate Init, ignoring");
                                }
                                ServiceToWorker::UpdateSecurityPolicy(_) | ServiceToWorker::UpdateComputerUseLocalPolicy(_) => {
                                    // Applied on the transport reader task, ahead of this
                                    // loop, so a policy change is never queued behind the
                                    // approval prompt it would resolve. Arriving here means
                                    // that interception was bypassed and the mirror is stale.
                                    error!(
                                        "Security policy update reached the main loop; \
                                         the policy mirror was not updated"
                                    );
                                }
                                ServiceToWorker::ApplyMediaSettings(payload) => {
                                    if interactive_route_active
                                        && let Some(producer) = media_producer.as_ref()
                                    {
                                        producer.apply_media_settings(payload);
                                    }
                                }
                                ServiceToWorker::AuthorizeWaylandPortal(payload) => {
                                    #[cfg(target_os = "linux")]
                                    match portal_broker.as_ref() {
                                        Some(broker) => {
                                            if let Err(error) = broker
                                                .authorize(payload.operation_id, payload.target)
                                                .await
                                            {
                                                warn!("Wayland Portal authorize command failed: {error}");
                                            }
                                        }
                                        None => warn!("Wayland Portal authorize command received without a Wayland broker"),
                                    }
                                    #[cfg(not(target_os = "linux"))]
                                    let _ = payload;
                                    #[cfg(not(target_os = "linux"))]
                                    warn!("Wayland Portal authorize command ignored on this platform");
                                }
                                ServiceToWorker::CancelWaylandPortal(payload) => {
                                    #[cfg(target_os = "linux")]
                                    if let Some(broker) = portal_broker.as_ref() {
                                        let _ = broker
                                            .cancel(&payload.operation_id, payload.generation)
                                            .await;
                                    }
                                    #[cfg(not(target_os = "linux"))]
                                    let _ = payload;
                                    #[cfg(not(target_os = "linux"))]
                                    warn!("Wayland Portal cancel command ignored on this platform");
                                }
                                ServiceToWorker::SetRemoteAccessState(payload) => {
                                    let current_version =
                                        remote_access_state_version.load(Ordering::Acquire);
                                    let was_locked =
                                        remote_access_locked.load(Ordering::Acquire);
                                    if payload.state_version > current_version {
                                        remote_access_locked.store(payload.locked, Ordering::Release);
                                        remote_access_state_version
                                            .store(payload.state_version, Ordering::Release);
                                    } else if payload.state_version == current_version
                                        && payload.locked
                                            != remote_access_locked.load(Ordering::Acquire)
                                    {
                                        error!(
                                            "Conflicting remote-access state at version {}; failing closed",
                                            payload.state_version
                                        );
                                        remote_access_locked.store(true, Ordering::Release);
                                    }
                                    let now_locked =
                                        remote_access_locked.load(Ordering::Acquire);
                                    let (cancelled_terminals, cancelled_transfers, cancelled_execs) =
                                        if now_locked && !was_locked {
                                            computer_use_broker.staged_payloads.clear_all();
                                            input_dispatcher.shutdown();
                                            let cancelled_terminals = if let Some(session) =
                                                desk_session.as_mut()
                                            {
                                                session.cancel_all_remote_activity().await
                                            } else {
                                                0
                                            };
                                            let cancelled_transfers = if let Some(dispatcher) =
                                                file_transfer_dispatcher.as_ref()
                                            {
                                                let count = dispatcher.active_transfer_count().await;
                                                dispatcher.shutdown().await;
                                                count
                                            } else {
                                                0
                                            };
                                            let cancelled_execs = exec_registry.cancel_all();
                                            if let Some(dispatcher) = clipboard_dispatcher.as_ref() {
                                                dispatcher.shutdown().await;
                                            }
                                            if let Some(dispatcher) =
                                                whiteboard_dispatcher.as_ref()
                                            {
                                                dispatcher.shutdown().await;
                                            }
                                            connection_ceilings.clear_all().await;
                                            if let Some(producer) = media_producer.as_ref() {
                                                producer.shutdown();
                                            }
                                            (
                                                cancelled_terminals,
                                                cancelled_transfers,
                                                cancelled_execs,
                                            )
                                        } else {
                                            (0, 0, 0)
                                        };
                                    let _ = writer_tx.send(
                                        WorkerToService::RemoteAccessStateApplied(
                                            RemoteAccessStateAppliedPayload {
                                                operation_id: payload.operation_id,
                                                state_version: remote_access_state_version
                                                    .load(Ordering::Acquire),
                                                cancelled_terminals,
                                                cancelled_transfers,
                                                cancelled_execs,
                                            },
                                        ),
                                    );
                                }
                                ServiceToWorker::SetInteractiveRoute(payload) => {
                                    // The daemon routes from our latest desktop report;
                                    // send a fresh one after every route change.
                                    desktop_report_now.store(true, Ordering::Release);
                                    // Close the input gate before stopping resources so no
                                    // event can slip into the old desktop during teardown.
                                    interactive_route_active = payload.active;
                                    if !payload.active {
                                        input_dispatcher.shutdown();
                                        if let Some(producer) = media_producer.as_ref() {
                                            producer.stop_all_media();
                                        }
                                    }
                                    let ack = WorkerToService::InteractiveRouteApplied(
                                        InteractiveRouteAppliedPayload {
                                            route_epoch: payload.route_epoch,
                                            active: payload.active,
                                            applied_at_unix_ms: SystemTime::now()
                                                .duration_since(UNIX_EPOCH)
                                                .unwrap_or_default()
                                                .as_millis()
                                                as u64,
                                        },
                                    );
                                    if writer_tx.send(ack).is_err() {
                                        error!("IPC writer task died while acknowledging interactive route");
                                        break;
                                    }
                                }
                                // Media-control IPC. Routed
                                // straight to the producer; the producer
                                // returns immediately (start_media spawns a
                                // dedicated capture thread) so the IPC loop
                                // stays responsive to the watchdog and the
                                // daemon's other commands.
                                ServiceToWorker::StartMedia(payload) => {
                                    if !interactive_route_active {
                                        warn!(
                                            "Dropping StartMedia for {} while resident worker is standby",
                                            payload.connection_id
                                        );
                                        continue;
                                    }
                                    if let Some(producer) = media_producer.as_ref() {
                                        info!(
                                            "Worker received StartMedia for {}: codec={:?}, fps={}",
                                            payload.connection_id,
                                            payload.video_codec,
                                            payload.fps,
                                        );
                                        // Snapshot the layout when capture starts
                                        // so we
                                        // can correlate "which device the
                                        // browser picked" (payload.video_device)
                                        // with "the current OS layout / which
                                        // monitor is primary right now".
                                        desk_virtual_display::log_active_displays_for_diagnostics(
                                            &format!(
                                                "StartMedia conn={} video_device={:?}",
                                                payload.connection_id,
                                                payload.video_device,
                                            ),
                                        );
                                        // Virtual display: cache the
                                        // original (preserves the user's
                                        // preferred physical capture target
                                        // across attach/detach cycles) and
                                        // hand the producer the active
                                        // payload (which may have
                                        // video_device overridden to the
                                        // attached virtual display).
                                        // Recorded only once the producer accepts it.
                                        let active = vd_state.active_for(&payload);
                                        let start_result = producer.start_media_with(active.clone(), |generation| {
                                            // Register input before the video thread starts, so its first
                                            // actual-stream geometry event cannot race ahead of this state.
                                            input_dispatcher.start_connection_with_generation(
                                                &active,
                                                generation,
                                            );
                                        });
                                        match start_result {
                                            StartMediaResult::Accepted(_) => {
                                                vd_state.record_start(payload);
                                            }
                                            StartMediaResult::AlreadyRunning => {
                                                warn!(
                                                    "Duplicate StartMedia for {}; existing connection state preserved",
                                                    active.connection_id
                                                );
                                                continue;
                                            }
                                            StartMediaResult::Cancelled(generation) => {
                                                vd_state.record_stop(&active.connection_id);
                                                input_dispatcher.stop_connection_if_generation(
                                                    &active.connection_id,
                                                    generation,
                                                );
                                                warn!(
                                                    "StartMedia for {} was cancelled before pipeline startup; dispatcher subscriptions were skipped",
                                                    active.connection_id
                                                );
                                                continue;
                                            }
                                        }
                                        // Subscribe the connection
                                        // to clipboard sync; the dispatcher
                                        // starts its polling loop on the first
                                        // active connection.
                                        if let Some(d) = clipboard_dispatcher.as_ref() {
                                            d.start_connection(&active).await;
                                        }
                                        // Subscribe the connection
                                        // to file transfer commands.
                                        if let Some(dispatcher) =
                                            file_transfer_dispatcher.as_ref()
                                        {
                                            dispatcher.start_connection(&active).await;
                                        }
                                        // Subscribe the connection
                                        // to whiteboard draw commands.
                                        if let Some(dispatcher) =
                                            whiteboard_dispatcher.as_ref()
                                        {
                                            dispatcher.start_connection(&active).await;
                                        }
                                    } else {
                                        warn!(
                                            "Worker received StartMedia but media producer is \
                                             not configured (no media_pipe_name in Init); ignoring"
                                        );
                                    }
                                }
                                ServiceToWorker::SetConnectionCeiling(payload) => {
                                    connection_ceilings
                                        .set(&payload.connection_id, payload.ceiling)
                                        .await;
                                }
                                ServiceToWorker::StopMedia(payload) => {
                                    input_dispatcher.stop_connection(&payload);
                                    vd_state.record_stop(&payload.connection_id);
                                    if let Some(producer) = media_producer.as_ref() {
                                        producer.stop_media(&payload);
                                    }
                                    if let Some(d) = clipboard_dispatcher.as_ref() {
                                        d.stop_connection(&payload).await;
                                    }
                                    if let Some(dispatcher) =
                                        file_transfer_dispatcher.as_ref()
                                    {
                                        dispatcher.stop_connection(&payload).await;
                                    }
                                    if let Some(dispatcher) =
                                        whiteboard_dispatcher.as_ref()
                                    {
                                        dispatcher.stop_connection(&payload).await;
                                    }
                                    if let Some(session) = desk_session.as_mut() {
                                        session.clear_file_permissions(&payload.connection_id);
                                    }
                                    connection_ceilings.clear(&payload.connection_id).await;
                                }
                                ServiceToWorker::ReleaseInputState(payload) => {
                                    input_dispatcher.release_connection_inputs(&payload);
                                    if let Some(producer) = media_producer.as_ref() {
                                        producer.clear_input_echo(
                                            &payload.connection_id,
                                            &payload.connection_epoch,
                                        );
                                    }
                                }
                                ServiceToWorker::ForceKeyframe(payload) => {
                                    if interactive_route_active
                                        && let Some(producer) = media_producer.as_ref()
                                    {
                                        producer.force_keyframe(&payload.connection_id);
                                    }
                                }
                                ServiceToWorker::UpdateMediaSettings(payload) => {
                                    if interactive_route_active
                                        && let Some(producer) = media_producer.as_ref()
                                    {
                                        producer.update_settings(payload);
                                    }
                                }
                                // Input IPC. The daemon already
                                // gated on `accept_control` /
                                // `accept_clipboard_sync` before sending,
                                // so the worker injects unconditionally.
                                ServiceToWorker::MouseInput(payload) => {
                                    if interactive_route_active {
                                        computer_use_broker.note_browser_input();
                                        let client_time = input_dispatcher.dispatch_mouse(&payload);
                                        register_input_echo(media_producer.as_deref(), &payload, client_time);
                                    }
                                }
                                ServiceToWorker::MouseMoveInput(payload) => {
                                    if interactive_route_active {
                                        let client_time = input_dispatcher.dispatch_mouse_move(&payload);
                                        register_input_echo(media_producer.as_deref(), &payload, client_time);
                                    }
                                }
                                ServiceToWorker::KeyboardInput(payload) => {
                                    if interactive_route_active {
                                        computer_use_broker.note_browser_input();
                                        let client_time = input_dispatcher.dispatch_keyboard(&payload);
                                        register_input_echo(media_producer.as_deref(), &payload, client_time);
                                    }
                                }
                                // Clipboard handlers route to
                                // the per-worker clipboard dispatcher when
                                // it was successfully constructed; otherwise
                                // log + drop so a worker without a clipboard
                                // backend stays alive for video / input.
                                ServiceToWorker::ClipboardWrite(payload) => {
                                    if let Some(d) = clipboard_dispatcher.as_ref() {
                                        d.handle_clipboard_write(payload).await;
                                    } else {
                                        warn!(
                                            "ClipboardWrite dropped — no clipboard backend on this worker"
                                        );
                                    }
                                }
                                ServiceToWorker::ClipboardRequest(payload) => {
                                    if let Some(d) = clipboard_dispatcher.as_ref() {
                                        d.handle_clipboard_request(payload).await;
                                    } else {
                                        warn!(
                                            "ClipboardRequest dropped — no clipboard backend on this worker"
                                        );
                                    }
                                }
                                ServiceToWorker::WhiteboardCommand(payload) => {
                                    if let Some(dispatcher) = whiteboard_dispatcher.as_ref() {
                                        dispatcher.handle_command(payload).await;
                                    }
                                }
                                // These typed requests replace the legacy
                                // `SignalingMessage` opaque envelope. The worker still
                                // dispatches through `DeskSession::
                                // handle_message` because the actual
                                // handlers in `service::signaling` are
                                // shared with the portable / DeskServer WS
                                // path and shouldn't be duplicated; we
                                // rebuild a lightweight `SignalingModel`
                                // from the typed payload so the existing
                                // arms keep working without duplicating the handlers.
                                ServiceToWorker::SetPrivateScreenVisibility(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::SetPrivateScreenVisibility,
                                            payload.request_id,
                                            Some(payload.connection_id),
                                            Some(&SetPrivateScreenVisibilityData {
                                                visible: payload.visible,
                                            }),
                                        )
                                        .await;
                                    }
                                }
                                // Manager-plane typed requests rebuild a
                                // SignalingModel with the original
                                // request_id so DeskSession::handle_message
                                // emits a response carrying that same
                                // request_id, which the desk_rx outbound
                                // classifier turns into the matching
                                // typed `WorkerToService::Manager*Response`.
                                ServiceToWorker::GetSystemInfo(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::GetSystemInfo,
                                            payload.request_id,
                                            payload.connection_id,
                                            Option::<&()>::None,
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::ListFiles(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::ListFiles,
                                            payload.request_id,
                                            Some(payload.connection_id),
                                            Some(&payload.params),
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::DeleteFile(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::DeleteFile,
                                            payload.request_id,
                                            Some(payload.connection_id),
                                            Some(&payload.request),
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::CreateDirectory(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::CreateDirectory,
                                            payload.request_id,
                                            Some(payload.connection_id),
                                            Some(&payload.request),
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::SetExecSandboxLabelIdle(_payload) => {
                                    #[cfg(windows)]
                                    crate::worker::exec_sandbox::set_idle_minutes(
                                        _payload.minutes,
                                    );
                                }
                                ServiceToWorker::SetLocale(payload) => {
                                    // The daemon has already persisted this; the
                                    // worker only brings its own process and
                                    // settings copy in line. Writing the file here
                                    // would push this worker's startup snapshot of
                                    // everything else back over the daemon's.
                                    let result = async {
                                        let locale = crate::locale::canonicalize(&payload.locale)
                                            .ok_or_else(|| {
                                                format!(
                                                    "unsupported locale {:?}",
                                                    payload.locale
                                                )
                                            })?;
                                        shared_settings_data.write().await.system.locale =
                                            Some(locale.to_string());
                                        crate::locale::set_global_locale(locale)?;
                                        Ok::<_, String>(locale.to_string())
                                    }
                                    .await;
                                    match result {
                                        Ok(locale) => {
                                            let _ = event_tx
                                                .send(WorkerToService::LocaleApplied(
                                                    LocaleAppliedPayload {
                                                        operation_id: payload.operation_id,
                                                        locale,
                                                    },
                                                ))
                                                .await;
                                        }
                                        Err(error) => {
                                            warn!("Worker failed to apply locale: {error}");
                                        }
                                    }
                                }
                                // Terminal-plane typed requests rebuild a
                                // SignalingModel with the original
                                // request_id (where applicable) so
                                // DeskSession::handle_message produces
                                // a response carrying that same id,
                                // which the desk_rx outbound classifier
                                // turns into the matching typed
                                // `WorkerToService::TerminalStarted` /
                                // `TerminalCommandsListed`. The body-less
                                // request types (`SendTerminalInput`,
                                // `ResizeTerminal`, `CloseTerminal`)
                                // ride `dispatch_typed_signaling`
                                // because the worker emits no response.
                                ServiceToWorker::StartTerminal(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::StartTerminal,
                                            payload.request_id,
                                            Some(payload.connection_id),
                                            Some(&payload.session),
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::SendTerminalInput(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling(
                                            session,
                                            SignalingType::SendTerminalInput,
                                            Some(payload.connection_id),
                                            &payload.data,
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::ResizeTerminal(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling(
                                            session,
                                            SignalingType::ResizeTerminal,
                                            Some(payload.connection_id),
                                            &payload.data,
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::CloseTerminal(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::CloseTerminal,
                                            // CloseTerminal has no response body
                                            // but the legacy handler still calls
                                            // `check_and_get_from_connection_id`
                                            // for logging — `dispatch_typed_*`
                                            // both feed it; we use the explicit
                                            // form so a future test can pin the
                                            // request_id surface in trace logs.
                                            "typed-ipc".to_string(),
                                            Some(payload.connection_id),
                                            Option::<&()>::None,
                                        )
                                        .await;
                                    }
                                }
                                ServiceToWorker::ListTerminalCommands(payload) => {
                                    if let Some(session) = desk_session.as_mut() {
                                        dispatch_typed_signaling_with_request_id(
                                            session,
                                            SignalingType::ListTerminalCommands,
                                            payload.request_id,
                                            payload.connection_id,
                                            Option::<&()>::None,
                                        )
                                        .await;
                                    }
                                }
                                // The daemon-side `dc.send` failed. The
                                // daemon already classified and logged the
                                // wire error; the worker owns transfer
                                // state and the browser-facing
                                // `TransferError` JSON shape, so it
                                // aborts the matching transfer and emits
                                // a `TransferError` over its file lane.
                                ServiceToWorker::FileTransferSendFailed(payload) => {
                                    if let Some(dispatcher) = file_transfer_dispatcher.as_ref() {
                                        dispatcher.handle_send_failed(payload).await;
                                    }
                                }
                                // Virtual display: the daemon owns the
                                // SwDevice handle; the worker owns
                                // attached_display tracking + the
                                // controller (driver pipe + CDS). The
                                // controller is the real Windows IDD
                                // implementation on Windows and a
                                // NotSupported stub on other platforms,
                                // so these arms run against an inert
                                // backend off-Windows.
                                ServiceToWorker::SetVirtualDisplayMode(payload) => {
                                    let controller = Arc::clone(&virtual_display_controller);
                                    let attached = vd_state.attached_display.clone();
                                    info!(
                                        "Worker received SetVirtualDisplayMode: \
                                         conn={}, req={}, target={}x{}@{}, attached={:?}",
                                        payload.connection_id,
                                        payload.request_id,
                                        payload.width,
                                        payload.height,
                                        payload.refresh_hz,
                                        attached.as_deref(),
                                    );
                                    let response = run_set_mode(controller, attached.clone(), payload).await;
                                    // Inspect the outcome *before* moving
                                    // `response` into `writer_tx.send` so we
                                    // can decide whether to refresh input
                                    // geometry after the reply has been
                                    // queued. Refresh after send keeps the
                                    // browser-facing ACK on the critical
                                    // path and the (best-effort, infallible)
                                    // refresh off it.
                                    let should_refresh = should_refresh_after_set_mode(&response);
                                    // Collect WGC-specific restart candidates BEFORE moving
                                    // `response` into the writer channel. WGC restart is NOT
                                    // gated by `should_refresh` (i.e. the IPC outcome variant):
                                    // `pipe_client::send_set_mode` triggers the IDD
                                    // Departure+Arrival cycle at the driver layer *before*
                                    // `apply_cds` runs, so a `DISP_CHANGE_BADMODE` returned by
                                    // `ChangeDisplaySettingsExW` still leaves WGC bound to a
                                    // dead HMONITOR even though the IPC outcome surfaces as
                                    // Failed. Refreshing input geometry, on the other hand,
                                    // is correctly gated on Applied: it would re-read the
                                    // unchanged display rect anyway. DXGI / GDI self-adapt
                                    // natively so we still filter them out.
                                    let restart_steps: Vec<RestartStep> =
                                        if let Some(producer) = media_producer.as_ref() {
                                            let producer_for_lookup = Arc::clone(producer);
                                            select_wgc_restart_steps(
                                                vd_state.restart_steps_for_attached(),
                                                attached.as_deref(),
                                                |id| producer_for_lookup.connection_capture_key(id),
                                            )
                                        } else {
                                            Vec::new()
                                        };
                                    info!(
                                        "SetVirtualDisplayMode processed: \
                                         applied={}, wgc_restart_steps={}",
                                        should_refresh,
                                        restart_steps.len(),
                                    );
                                    if writer_tx.send(response).is_err() {
                                        warn!(
                                            "writer task closed; dropping VirtualDisplayMode \
                                             response"
                                        );
                                    }
                                    if should_refresh {
                                        // The connections matching the
                                        // attached display were already
                                        // retargeted onto it by the Attach
                                        // path; refresh_geometry rewrites
                                        // their stale rect to the
                                        // freshly-applied resolution.
                                        input_dispatcher.refresh_geometry(attached.as_deref());
                                    }
                                    if !restart_steps.is_empty()
                                        && let Some(producer) = media_producer.as_ref()
                                    {
                                        // Dedup so two WGC connections sharing the same
                                        // (backend, device_name) slot only trigger one
                                        // registry eviction.
                                        let keys_to_invalidate = dedup_capture_keys(
                                            &restart_steps,
                                            |id| producer.connection_capture_key(id),
                                        );
                                        for key in &keys_to_invalidate {
                                            let evicted = producer.invalidate_capture_key(key);
                                            info!(
                                                "SetVirtualDisplayMode: invalidated capture key \
                                                 backend={} device={} evicted={}",
                                                key.backend, key.device_name, evicted,
                                            );
                                        }
                                        for step in restart_steps {
                                            producer.stop_media(&StopMediaPayload {
                                                connection_id: step.connection_id.clone(),
                                                connection_epoch: step.active.connection_epoch.clone(),
                                            });
                                            let connection_id = step.connection_id.clone();
                                            producer.start_media_with(step.active, |generation| {
                                                input_dispatcher.set_connection_generation_if_present(
                                                    &connection_id,
                                                    generation,
                                                );
                                            });
                                        }
                                    }
                                }
                                ServiceToWorker::SetPhysicalDisplayMode(payload) => {
                                    let _topology_guard = topology_lock.lock().await;
                                    let target = payload.device_name.clone();
                                    let requester = payload.connection_id.clone();
                                    let restart_steps = vd_state
                                        .restart_steps_for_display(&target)
                                        .into_iter()
                                        .filter(|step| step.active.start_video)
                                        .collect::<Vec<_>>();
                                    let capture_encoder = vd_state
                                        .active_start_payload
                                        .get(&payload.connection_id)
                                        .filter(|active| {
                                            active.connection_epoch == payload.connection_epoch
                                                && active.start_video
                                                && active.video_device.as_deref() == Some(target.as_str())
                                                && active.image_capture == payload.capture_backend
                                        })
                                        .map(|active| active.video_encoder)
                                        .filter(|_| media_producer.is_some());
                                    let capture_encoders = capture_encoder.map(|requester_encoder| {
                                        let mut encoders = restart_steps
                                            .iter()
                                            .map(|step| step.active.video_encoder)
                                            .collect::<Vec<_>>();
                                        if !encoders.contains(&requester_encoder) {
                                            encoders.push(requester_encoder);
                                        }
                                        encoders
                                    });
                                    let mut response = physical_display::run_mode(
                                        payload,
                                        capture_encoders,
                                    )
                                    .await;
                                    let changed = matches!(
                                        &response,
                                        WorkerToService::PhysicalDisplayMode(result)
                                            if matches!(
                                                &result.outcome,
                                                desk_ipc_protocol::message::PhysicalDisplayModeOutcome::Applied(data)
                                                    if data.changed
                                            )
                                    );
                                    if changed {
                                        // Changing one monitor's mode can move
                                        // neighbouring monitors in the desktop
                                        // coordinate space. Refresh every active
                                        // connection immediately, even if the OS
                                        // display-change callback arrives late.
                                        input_dispatcher.refresh_geometry(None);
                                        if let Some(producer) = media_producer.as_ref() {
                                            let frame_probes = restart_steps.iter().map(|step| {
                                                (step.connection_id.clone(), step.active.video_encoder)
                                            }).collect::<Vec<_>>();
                                            let keys = dedup_capture_keys(&restart_steps, |id| {
                                                producer.connection_capture_key(id)
                                            });
                                            for key in &keys {
                                                producer.invalidate_capture_key(key);
                                            }
                                            for step in restart_steps {
                                                producer.stop_media(&StopMediaPayload {
                                                    connection_id: step.connection_id.clone(),
                                                    connection_epoch: step.active.connection_epoch.clone(),
                                                });
                                                let connection_id = step.connection_id.clone();
                                                producer.start_media_with(step.active, |generation| {
                                                    input_dispatcher.set_connection_generation_if_present(
                                                        &connection_id,
                                                        generation,
                                                    );
                                                });
                                            }
                                            if !frame_probes.is_empty() {
                                                let deadline = tokio::time::Instant::now()
                                                    + std::time::Duration::from_secs(8);
                                                let mut frame_error = None;
                                                for (connection_id, encoder_id) in frame_probes {
                                                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                                                    match producer.wait_for_valid_frame(
                                                        &connection_id,
                                                        encoder_id,
                                                        remaining,
                                                    ).await {
                                                        Ok((width, height)) => {
                                                            if connection_id == requester
                                                                && let WorkerToService::PhysicalDisplayMode(result) = &mut response
                                                                && let desk_ipc_protocol::message::PhysicalDisplayModeOutcome::Applied(data) = &mut result.outcome
                                                            {
                                                                data.pixel_width = width;
                                                                data.pixel_height = height;
                                                            }
                                                        }
                                                        Err(reason) => {
                                                            frame_error = Some(format!("connection {connection_id}: {reason}"));
                                                            break;
                                                        }
                                                    }
                                                }
                                                if let Some(reason) = frame_error {
                                                    warn!("Physical display new frame unavailable: {reason}");
                                                    if let WorkerToService::PhysicalDisplayMode(result) = &mut response
                                                        && let desk_ipc_protocol::message::PhysicalDisplayModeOutcome::Applied(data) = &result.outcome
                                                    {
                                                        result.outcome = physical_display::rollback_after_failed_frame(
                                                            target.clone(),
                                                            data.clone(),
                                                            reason,
                                                        ).await;
                                                    }
                                                        let steps = vd_state.restart_steps_for_display(&target)
                                                            .into_iter()
                                                            .filter(|step| step.active.start_video)
                                                            .collect::<Vec<_>>();
                                                        let keys = dedup_capture_keys(&steps, |id| {
                                                            producer.connection_capture_key(id)
                                                        });
                                                        for key in &keys {
                                                            producer.invalidate_capture_key(key);
                                                        }
                                                        for step in steps {
                                                            producer.stop_media(&StopMediaPayload {
                                                                connection_id: step.connection_id.clone(),
                                                                connection_epoch: step.active.connection_epoch.clone(),
                                                            });
                                                            let connection_id = step.connection_id.clone();
                                                            producer.start_media_with(step.active, |generation| {
                                                                input_dispatcher.set_connection_generation_if_present(
                                                                    &connection_id,
                                                                    generation,
                                                                );
                                                            });
                                                        }
                                                        input_dispatcher.refresh_geometry(None);
                                                }
                                            }
                                        }
                                    }
                                    if writer_tx.send(response).is_err() {
                                        warn!("writer task closed; dropping PhysicalDisplayMode response");
                                    }
                                    // A new viewer can request its device list before the OS
                                    // display-change callback is delivered. Even a failed or
                                    // no-op request needs a fresh snapshot: a local mode change
                                    // can arrive while the daemon still has a pending operation,
                                    // so its earlier callback is deliberately not reconciled.
                                    // Queue the snapshot after the mode result. FIFO delivery
                                    // lets the daemon clear the pending fence before comparing
                                    // the actual selector with its restore record.
                                    let build_desktop_name = init_payload.desktop_name.clone();
                                    let has_tauri = init_payload.host_upstream_url.is_some();
                                    match tokio::task::spawn_blocking(move || {
                                        MediaProducer::build_capabilities(
                                            build_desktop_name.as_deref(),
                                            has_tauri,
                                        )
                                    }).await {
                                        Ok(mut refreshed) => {
                                            if worker_profile == WorkerProfile::RestrictedDesktop {
                                                refreshed.audio_codecs.clear();
                                                refreshed.audio_encoders.clear();
                                                refreshed.audio_device_list.clear();
                                                refreshed.has_tauri = false;
                                            }
                                            if writer_tx.send(WorkerToService::Capabilities(refreshed)).is_err() {
                                                warn!("writer task closed; dropping physical-display capabilities");
                                            }
                                        }
                                        Err(error) => warn!("Physical-display capability refresh failed: {error}"),
                                    }
                                }
                                ServiceToWorker::AttachVirtualDisplay(payload) => {
                                    info!(
                                        "Worker received AttachVirtualDisplay: instance_id={}",
                                        payload.instance_id,
                                    );
                                    // The daemon (Session 0) cannot resolve
                                    // the GDI display name; we do it here in
                                    // the user session via
                                    // `desk_virtual_display::resolve_display_name`,
                                    // with bounded backoff retries to cover
                                    // the IDD bring-up window. The supervisor
                                    // uses our reply to decide whether to
                                    // promote its state machine to Attached.
                                    let instance_id = payload.instance_id;
                                    let outcome = resolve_attach_with_backoff(
                                        &instance_id,
                                        desk_virtual_display::resolve_display_name,
                                        tokio::time::sleep,
                                    )
                                    .await;
                                    if let VirtualDisplayAttachOutcome::Attached(ref display_name) =
                                        outcome
                                    {
                                        info!(
                                            "Resolved virtual display instance_id {} -> {}",
                                            instance_id, display_name,
                                        );
                                        // Log the full GDI layout right after a
                                        // new IDD monitor attaches, so it is
                                        // visible whether Windows made it the
                                        // primary by default — the suspected
                                        // reason the virtual display sorts
                                        // first and the Tauri prompt opens on
                                        // it instead of the screen the local
                                        // user is watching.
                                        desk_virtual_display::log_active_displays_for_diagnostics(
                                            &format!("post-attach virtual={display_name}")
                                        );
                                        let steps = vd_state
                                            .rebuild_active_for_attach(Some(display_name.clone()));
                                        for step in steps {
                                            if let Some(producer) = media_producer.as_ref() {
                                                producer.stop_media(&StopMediaPayload {
                                                    connection_id: step.connection_id.clone(),
                                                    connection_epoch: step.active.connection_epoch.clone(),
                                                });
                                                let connection_id = step.connection_id.clone();
                                                producer.start_media_with(
                                                    step.active.clone(),
                                                    |generation| {
                                                        input_dispatcher.set_connection_generation_if_present(
                                                            &connection_id,
                                                            generation,
                                                        );
                                                    },
                                                );
                                            }
                                            // Mirror the producer Stop+Start
                                            // on the input side: retarget
                                            // updates `video_device` and
                                            // rewrites the SharedMonitorGeometry
                                            // so the very next mouse event
                                            // lands on the new capture
                                            // surface. Without this the
                                            // virtual display would render
                                            // but mouse would still target
                                            // the previous physical screen.
                                            input_dispatcher.retarget_connection(&step.active);
                                        }
                                    } else {
                                        warn!(
                                            "Failed to resolve virtual display instance_id {}; \
                                             not updating attached_display",
                                            instance_id,
                                        );
                                    }
                                    let result_msg = WorkerToService::VirtualDisplayAttachResult(
                                        VirtualDisplayAttachResultPayload {
                                            instance_id,
                                            outcome,
                                        },
                                    );
                                    if writer_tx.send(result_msg).is_err() {
                                        warn!(
                                            "writer task closed; dropping \
                                             VirtualDisplayAttachResult"
                                        );
                                    }
                                }
                                ServiceToWorker::DetachVirtualDisplay => {
                                    info!("Worker received DetachVirtualDisplay");
                                    // Snapshot layout the instant the worker is told
                                    // to detach, before any teardown runs.
                                    // Useful for understanding what state
                                    // we were in just before the IDD goes
                                    // away (paired with the post-attach log
                                    // for the next cycle).
                                    desk_virtual_display::log_active_displays_for_diagnostics(
                                        "pre-detach",
                                    );
                                    // By this point the daemon should have already
                                    // sent SetVirtualDisplayExclusive(false)
                                    // and awaited idle. But if a protocol
                                    // violation lands a Detach while
                                    // exclusive_layout is still Some, run
                                    // leave_exclusive on a spawned task so
                                    // the IPC loop is never blocked by CDS.
                                    let leftover = vd_state
                                        .exclusive_layout
                                        .lock()
                                        .ok()
                                        .and_then(|mut g| g.take());
                                    if let Some(layout) = leftover {
                                        error!(
                                            "daemon protocol violation: \
                                             DetachVirtualDisplay arrived while exclusive_layout \
                                             is still Some; spawning fire-and-forget leave"
                                        );
                                        tokio::spawn(async move {
                                            let res = tokio::task::spawn_blocking(move || {
                                                desk_virtual_display::leave_exclusive(&layout)
                                            })
                                            .await;
                                            match res {
                                                Ok(Ok(())) => {}
                                                Ok(Err(e)) => warn!(
                                                    "[virtual-display] fire-and-forget \
                                                     leave_exclusive failed: {e:?}"
                                                ),
                                                Err(je) => warn!(
                                                    "[virtual-display] fire-and-forget leave \
                                                     join: {je}"
                                                ),
                                            }
                                        });
                                    }
                                    let steps = vd_state.rebuild_active_for_attach(None);
                                    for step in steps {
                                        if let Some(producer) = media_producer.as_ref() {
                                            producer.stop_media(&StopMediaPayload {
                                                connection_id: step.connection_id.clone(),
                                                connection_epoch: step.active.connection_epoch.clone(),
                                            });
                                            let connection_id = step.connection_id.clone();
                                            producer.start_media_with(
                                                step.active.clone(),
                                                |generation| {
                                                    input_dispatcher.set_connection_generation_if_present(
                                                        &connection_id,
                                                        generation,
                                                    );
                                                },
                                            );
                                        }
                                        // Detach restores the original
                                        // physical capture target; retarget
                                        // walks the input state back so
                                        // the cursor lands on the
                                        // physical display again.
                                        input_dispatcher.retarget_connection(&step.active);
                                    }
                                }
                                ServiceToWorker::RefreshCapabilities => {
                                    // Daemon (typically the
                                    // `VirtualDisplaySupervisor` on the
                                    // Attaching -> Attached or
                                    // Attached -> Disabled edge) asked
                                    // us to re-enumerate displays and
                                    // re-publish capabilities. We
                                    // re-use the `desktop_name` /
                                    // `host_upstream_url` context from
                                    // the cached `init_payload` so the
                                    // daemon's snapshot stays
                                    // consistent with the initial
                                    // Capabilities the worker sent at
                                    // startup.
                                    info!("Worker received RefreshCapabilities");
                                    let build_desktop_name =
                                        init_payload.desktop_name.clone();
                                    let has_tauri =
                                        init_payload.host_upstream_url.is_some();
                                    match tokio::task::spawn_blocking(move || {
                                        MediaProducer::build_capabilities(
                                            build_desktop_name.as_deref(),
                                            has_tauri,
                                        )
                                    })
                                    .await
                                    {
                                        Ok(capabilities) => {
                                            if writer_tx
                                                .send(WorkerToService::Capabilities(capabilities))
                                                .is_err()
                                            {
                                                warn!("writer task closed; dropping refreshed Capabilities");
                                            }
                                        }
                                        Err(error) => warn!(
                                            "RefreshCapabilities blocking task failed: {error}"
                                        ),
                                    }
                                }
                                ServiceToWorker::SetVirtualDisplayExclusive(payload) => {
                                    info!(
                                        "Worker received SetVirtualDisplayExclusive \
                                         op_id={} desired={} prompt_ms={}",
                                        payload.op_id,
                                        payload.desired,
                                        payload.prompt_duration_ms
                                    );
                                    // Hand off to the coordinator; the
                                    // IPC loop does NOT await here so
                                    // a multi-second prompt + CDS does
                                    // not stall heartbeats or block
                                    // subsequent Detach commands.
                                    exclusive_coord.request(
                                        payload.op_id,
                                        payload.desired,
                                        payload.prompt_duration_ms,
                                        vd_state.attached_display.clone(),
                                        Arc::clone(&vd_state.exclusive_layout),
                                        writer_tx.clone(),
                                    );
                                }
                                ServiceToWorker::InvokeAgentCapability(payload) => {
                                    info!(
                                        "Worker received InvokeAgentCapability req={} conn={:?}",
                                        payload.request_id, payload.connection_id,
                                    );
                                    // Run the collector off the IPC loop so a
                                    // slow read (process enumeration, screen
                                    // capture, docker probe, ...) never stalls
                                    // heartbeats or other commands. The reply
                                    // rides the same `writer_tx` every other
                                    // worker → daemon message uses; capability-
                                    // level errors travel inside the
                                    // `AgentOutcome`, not the transport state.
                                    let writer_tx = writer_tx.clone();
                                    let agent_settings = shared_settings.clone();
                                    let computer_use_broker = computer_use_broker.clone();
                                    tokio::spawn(async move {
                                        let agent = LocalDeviceAgent::with_settings_and_broker(
                                            agent_settings,
                                            computer_use_broker,
                                        )
                                        .with_audit(std::sync::Arc::new(
                                            crate::worker::agent::audit_sink::LogAuditSink,
                                        ));
                                        let outcome = match agent.invoke(payload.envelope.into()).await {
                                            Ok(output) => AgentOutcome::Ok(output),
                                            Err(error) => AgentOutcome::Err(error),
                                        };
                                        if writer_tx
                                            .send(WorkerToService::AgentCapabilityCompleted(
                                                AgentResponsePayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    outcome,
                                                },
                                            ))
                                            .is_err()
                                        {
                                            warn!(
                                                "writer task closed; dropping AgentCapabilityCompleted"
                                            );
                                        }
                                    });
                                }
                                ServiceToWorker::InvokeRemoteRead(payload) => {
                                    info!(
                                        "Worker received InvokeRemoteRead req={}",
                                        payload.request_id
                                    );
                                    // The daemon gated this read; it runs as the
                                    // session user off the IPC loop, and only the
                                    // redacted result leaves the worker.
                                    let writer_tx = writer_tx.clone();
                                    let agent_settings = shared_settings.clone();
                                    let computer_use_broker = computer_use_broker.clone();
                                    tokio::spawn(async move {
                                        let agent = LocalDeviceAgent::with_settings_and_broker(
                                            agent_settings,
                                            computer_use_broker,
                                        )
                                        .with_audit(std::sync::Arc::new(
                                            crate::worker::agent::audit_sink::LogAuditSink,
                                        ));
                                        let result = crate::agent_adapter::remote_read::read_for_daemon(
                                            &agent,
                                            payload.envelope.into(),
                                        )
                                        .await;
                                        if writer_tx
                                            .send(WorkerToService::RemoteReadCompleted(
                                                desk_ipc_protocol::message::RemoteReadCompletedPayload {
                                                    request_id: payload.request_id,
                                                    result,
                                                },
                                            ))
                                            .is_err()
                                        {
                                            warn!("writer task closed; dropping RemoteReadCompleted");
                                        }
                                    });
                                }
                                ServiceToWorker::FileRecoveryQuotaReplied(reply) => {
                                    file_recovery_quota.complete(reply);
                                }
                                ServiceToWorker::ApplicationHostStarted(outcome) => {
                                    #[cfg(windows)]
                                    crate::windows_application_host::complete_service_host_start(
                                        outcome,
                                    );
                                    #[cfg(not(windows))]
                                    let _ = outcome;
                                }
                                ServiceToWorker::RevokeExecSandboxLabels(payload) => {
                                    let reply_tx = writer_tx.clone();
                                    tokio::spawn(async move {
                                        let request_id = payload.request_id.clone();
                                        let reply = tokio::task::spawn_blocking(move || {
                                            crate::worker::exec_sandbox::revoke_for_daemon(&payload)
                                        })
                                        .await
                                        .unwrap_or_else(|_| desk_ipc_protocol::message::RevokeExecSandboxLabelsReply {
                                            request_id,
                                            revoked: 0,
                                            in_use: 0,
                                            error: Some("revocation task failed".into()),
                                        });
                                        let _ = reply_tx.send(WorkerToService::ExecSandboxLabelsRevoked(reply));
                                    });
                                }
                                ServiceToWorker::ManageLocalFileRecovery(payload) => {
                                    let quota = file_recovery_quota.clone();
                                    let root = worker_data_dir.clone();
                                    let reply_tx = writer_tx.clone();
                                    tokio::spawn(async move {
                                        let request_id = payload.request_id.clone();
                                        let outcome = tokio::task::spawn_blocking(move || {
                                            crate::file_recovery_service::local::execute_worker(root.as_deref(), quota, &payload)
                                        }).await.unwrap_or(Err(desk_agent_protocol::file_recovery::FileRecoveryFailure::StorageUnavailable));
                                        let _ = reply_tx.send(WorkerToService::LocalFileRecoveryManaged(
                                            desk_ipc_protocol::local_file_recovery::LocalFileRecoveryReply { request_id, outcome }
                                        ));
                                    });
                                }
                                ServiceToWorker::ManageFileRecovery(payload) => {
                                    let quota = file_recovery_quota.clone();
                                    let root = worker_data_dir.clone();
                                    let reply_tx = writer_tx.clone();
                                    tokio::spawn(async move {
                                        let reply = file_recovery_answer(payload, move |request| {
                                            crate::file_recovery_service::execute(root.as_deref(), request, Some(&quota))
                                        }).await;
                                        let _ = reply_tx.send(WorkerToService::FileRecoveryManaged(reply));
                                    });
                                }
                                ServiceToWorker::StageComputerActionPayload(payload) => {
                                    let reply = match computer_use_broker
                                        .staged_payloads
                                        .ingest(&payload.payload)
                                    {
                                        Ok(staged) => desk_ipc_protocol::message::ComputerActionPayloadStagedIpc {
                                            request_id: payload.request_id,
                                            connection_id: payload.connection_id,
                                            staged: Some(staged),
                                            error_message: None,
                                        },
                                        Err(error_message) => desk_ipc_protocol::message::ComputerActionPayloadStagedIpc {
                                            request_id: payload.request_id,
                                            connection_id: payload.connection_id,
                                            staged: None,
                                            error_message: Some(error_message),
                                        },
                                    };
                                    let _ = writer_tx.send(WorkerToService::ComputerActionPayloadStaged(reply));
                                }
                                ServiceToWorker::ComputerTurnStatus(reply) => {
                                    #[cfg(target_os = "linux")]
                                    computer_use_broker.apply_linux_input_turn_status(&reply);
                                    #[cfg(not(target_os = "linux"))]
                                    let _ = reply;
                                }
                                ServiceToWorker::ComputerActionPlan(payload) => {
                                    let file_recovery_quota = file_recovery_quota.clone();
                                    let plan = payload.plan;
                                    let reject_reason = plan
                                        .validate()
                                        .err()
                                        .map(|error| format!("invalid Computer Use plan: {error}"))
                                        .or_else(|| {
                                            (plan.actions.len() != 1 && !crate::worker::agent::application_batch::supports(&plan.actions)).then(|| {
                                                "the edge Computer Action broker accepts exactly one action"
                                                    .to_string()
                                            })
                                        });
                                    if let Some(reason) = reject_reason {
                                        let _ = writer_tx.send(
                                            WorkerToService::ComputerActionStarted(
                                                ComputerActionStartedPayload {
                                                    request_id: payload.request_id.clone(),
                                                    connection_id: payload.connection_id.clone(),
                                                    started: ComputerActionStarted {
                                                        work_id: plan.work_id.clone(),
                                                        action_request_id: plan.action_request_id.clone(),
                                                        execution_generation: plan.execution_generation.clone(),
                                                        disposition: ComputerActionStartDisposition::DefinitelyNotStarted,
                                                        executor_accepted: false,
                                                        reason: Some(reason.clone()),
                                                    },
                                                },
                                            ),
                                        );
                                        let _ = writer_tx.send(
                                            WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    completed: ComputerActionCompleted {
                                                        work_id: plan.work_id,
                                                        action_request_id: plan.action_request_id,
                                                        execution_generation: plan.execution_generation,
                                                        result: ComputerActionResultClass::DefinitelyNotStarted,
                                                        facts: vec![],
                                                        message: Some(reason),
                                                        output: None,
                                                    },
                                                },
                                            ),
                                        );
                                        continue;
                                    }

                                    #[cfg(target_os = "linux")]
                                    let linux_input_control = computer_use_broker.linux_input_control_generation();
                                    if let Some(completed) = crate::worker::agent::application_launch::admitted::replay(worker_data_dir.as_deref(), &plan) {
                                        let _ = writer_tx.send(WorkerToService::ComputerActionCompleted(
                                            ComputerActionCompletedPayload {
                                                request_id: payload.request_id,
                                                connection_id: payload.connection_id,
                                                completed,
                                            },
                                        ));
                                        continue;
                                    }

                                    // Every action that uses the input monitor extends
                                    // its window to the plan's expiry. A cold monitor
                                    // starts off the loop; the plan re-enters here.
                                    let monitor_admission = match cold_start_waits.finish(&plan) {
                                        Some(admission) => admission,
                                        None => {
                                            let need = crate::worker::agent::computer_use_writer::plan_input_monitor_need(&plan);
                                            match computer_use_broker.input_window() {
                                                Some(window)
                                                    if need != crate::worker::agent::computer_use_writer::InputMonitorNeed::None
                                                        && !window.extend(super::input_window_admission::plan_deadline(&plan)) =>
                                                {
                                                    let requeue_tx = action_requeue_tx.clone();
                                                    let parked = desk_ipc_protocol::message::ComputerActionPlanPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        plan: plan.clone(),
                                                        file_recovery: payload.file_recovery,
                                                        turn_authority: payload.turn_authority,
                                                    };
                                                    cold_start_waits.begin(&plan, need, window, move || {
                                                        let _ = requeue_tx.send(Some(ServiceToWorker::ComputerActionPlan(parked)));
                                                    });
                                                    continue;
                                                }
                                                _ => Ok(()),
                                            }
                                        }
                                    };
                                    let action_settings = shared_settings.read().await;
                                    let ceiling = action_settings.computer_use.clone();
                                    let selected_display = action_settings.desk.video_device_name.clone();
                                    drop(action_settings);
                                    let lease = crate::worker::agent::computer_use_writer::WriterLeaseRequest {
                                        scope: crate::worker::agent::computer_use_writer::scope_for_action(
                                            &plan.actions[0].action, &plan.adapter,
                                        ),
                                        work_id: plan.work_id.clone(),
                                        action_request_id: plan.action_request_id.clone(),
                                        execution_generation: plan.execution_generation.clone(),
                                        interactive_session_incarnation: plan.interactive_session_incarnation.clone(),
                                        approved_actor_id: plan.approved_actor_id.clone(),
                                        expires_at: desk_utils::datetime::parse_rfc3339(&plan.expires_at)
                                            .unwrap_or_else(|_| jiff::Timestamp::now() - jiff::SignedDuration::from_secs(1)),
                                    };
                                    let action_preflight = monitor_admission.and_then(|()| super::input_window_admission::admit_unexpired(&plan, jiff::Timestamp::now())).and_then(|()| if crate::worker::agent::application_batch::supports(&plan.actions) { computer_use_broker.preflight_application_batch(&plan.actions,&ceiling).map_err(|e|e.message) } else { match &plan.actions[0].action {
                                        ComputerActionKind::UiInApplication { application, action } => computer_use_broker
                                            .require_ui_application(&plan.actions[0].target, application)
                                            .and_then(|_| computer_use_broker.preflight_ui_action(&plan.actions[0].target, action, &ceiling))
                                            .map_err(|error| error.message),
                                        ComputerActionKind::BackgroundInput { application, input, geometry } => computer_use_broker.preflight_background_input(&plan.actions[0].target,application,input,geometry.as_ref(),&ceiling).map_err(|e|e.message),
                                        ComputerActionKind::WaylandOutputInput(action) => {
                                            #[cfg(target_os = "linux")]
                                            { computer_use_broker.preflight_wayland_output(&plan.actions[0].target, action, &ceiling).map_err(|error| error.message) }
                                            #[cfg(not(target_os = "linux"))]
                                            { let _ = action; Err("Wayland output input is unavailable on this platform".into()) }
                                        }
                                        ComputerActionKind::RawInput(action) => computer_use_broker
                                            .preflight_raw_input(
                                                &plan.actions[0].target,
                                                action,
                                                &ceiling,
                                                &selected_display,
                                            )
                                            .map_err(|error| error.message),
                                        // The file workspace is not Computer Use. Each file
                                        // operation is checked against its approved directory,
                                        // file version and recovery storage where it runs.
                                        ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                                            bundle_sha256,
                                            ..
                                        }) => {
                                            if computer_use_broker.staged_payloads.has_ready(
                                                &plan.work_id,
                                                &plan.action_request_id,
                                                &plan.execution_generation,
                                                bundle_sha256,
                                            ) {
                                                Ok(())
                                            } else {
                                                Err("staged skill bundle payload is missing or expired".to_string())
                                            }
                                        }
                                        ComputerActionKind::File(_)
                                        | ComputerActionKind::DocumentConversion(_) => Ok(()),
                                        ComputerActionKind::Browser(request) => {
                                            if !ceiling.enabled || !ceiling.browser_semantic {
                                                Err("browser semantic control is disabled by the host-local ceiling".to_string())
                                            } else {
                                                computer_use_broker
                                                    .preflight_browser_action(
                                                        &plan.actions[0].target,
                                                        request,
                                                    )
                                                    .map_err(|error| error.to_string())
                                            }
                                        }
                                        ComputerActionKind::LaunchApplication(binding) => computer_use_broker
                                            .preflight_launch(binding, &ceiling).map_err(|error| error.message),
                                        ComputerActionKind::Communication(request) => {
                                            if !ceiling.communication_handoff_enabled() {
                                                Err("communication handoff is disabled by the host-local ceiling".to_string())
                                            } else {
                                                computer_use_broker
                                                    .preflight_outlook_new_handoff(
                                                        &plan.actions[0].target,
                                                        request,
                                                    )
                                                .map_err(|error| error.message)
                                            }
                                        }
                                        ComputerActionKind::SpreadsheetLive(_)
                                        | ComputerActionKind::DocumentLive(_)
                                        | ComputerActionKind::PresentationLive(_)
                                        | ComputerActionKind::SpreadsheetLiveBatch(_)
                                        | ComputerActionKind::DocumentLiveBatch(_)
                                        | ComputerActionKind::PresentationLiveBatch(_) => {
                                            #[cfg(windows)]
                                            {
                                                crate::worker::agent::windows_office_batch::preflight(&computer_use_broker, &plan, &ceiling)
                                                    .map_err(|error| error.message)
                                            }
                                            #[cfg(target_os = "macos")]
                                            {
                                                computer_use_broker
                                                    .preflight_iwork_action(
                                                        &plan.actions[0].target,
                                                        &plan.actions[0].action,
                                                        &ceiling,
                                                    )
                                                    .map_err(|error| error.message)
                                            }
                                            #[cfg(not(any(target_os = "macos", windows)))]
                                            {
                                                Err("the live document adapter is unavailable on this platform".to_string())
                                            }
                                        }
                                        _ => Err("this Computer Action adapter is not enabled".to_string()),
                                    }
                                    });
                                    let preflight = action_preflight.and_then(|()| {
                                        computer_use_broker
                                            .acquire_writer_lease(lease)
                                            .map(|_| ())
                                            .map_err(|error| error.message)?;
                                        #[cfg(target_os = "linux")]
                                        if let Err(error) = computer_use_broker.bind_linux_input_action(linux_input_control, &plan, payload.turn_authority.as_deref()) {
                                            computer_use_broker.release_writer_lease(&plan.execution_generation);
                                            return Err(error.message);
                                        }
                                        Ok(())
                                    });
                                    if let Err(reason) = preflight {
                                        let _ = writer_tx.send(
                                            WorkerToService::ComputerActionStarted(
                                                ComputerActionStartedPayload {
                                                    request_id: payload.request_id.clone(),
                                                    connection_id: payload.connection_id.clone(),
                                                    started: ComputerActionStarted {
                                                        work_id: plan.work_id.clone(),
                                                        action_request_id: plan.action_request_id.clone(),
                                                        execution_generation: plan.execution_generation.clone(),
                                                        disposition: ComputerActionStartDisposition::DefinitelyNotStarted,
                                                        executor_accepted: false,
                                                        reason: Some(reason.clone()),
                                                    },
                                                },
                                            ),
                                        );
                                        let _ = writer_tx.send(
                                            WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    completed: ComputerActionCompleted {
                                                        work_id: plan.work_id,
                                                        action_request_id: plan.action_request_id,
                                                        execution_generation: plan.execution_generation,
                                                        result: ComputerActionResultClass::DefinitelyNotStarted,
                                                        facts: vec![],
                                                        message: Some(reason),
                                                        output: None,
                                                    },
                                                },
                                            ),
                                        );
                                        continue;
                                    }

                                    let _ = writer_tx.send(
                                        WorkerToService::ComputerActionStarted(
                                            ComputerActionStartedPayload {
                                                request_id: payload.request_id.clone(),
                                                connection_id: payload.connection_id.clone(),
                                                started: ComputerActionStarted {
                                                    work_id: plan.work_id.clone(),
                                                    action_request_id: plan.action_request_id.clone(),
                                                    execution_generation: plan.execution_generation.clone(),
                                                    disposition: ComputerActionStartDisposition::MayHaveStarted,
                                                    executor_accepted: true,
                                                    reason: None,
                                                },
                                            },
                                        ),
                                    );
                                    let action_data_root = worker_data_dir.clone();
                                    let action_writer = writer_tx.clone();
                                    let action_broker = computer_use_broker.clone();
                                    let application_settings = shared_settings.clone();
                                    tokio::spawn(async move {
                                        let generation = plan.execution_generation.clone();
                                        if matches!(&plan.actions[0].action, ComputerActionKind::LaunchApplication(_)) {
                                            let completed = crate::worker::agent::application_launch::admitted::run(
                                                action_broker, application_settings, action_data_root, plan,
                                            ).await;
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    completed,
                                                },
                                            ));
                                            return;
                                        }
                                        if crate::worker::agent::application_batch::supports(&plan.actions) {
                                            let steps = plan.actions.clone();
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let background = matches!(&steps[0].action, ComputerActionKind::BackgroundInput {..});
                                            let result = tokio::task::spawn_blocking(move || {
                                                let guard_broker = broker.clone();
                                                let guard_generation = generation_for_call.clone();
                                                let guard_settings = application_settings.clone();
                                                let guard_ceiling = application_settings.blocking_read().computer_use.clone();
                                                let run = move || {
                                                Ok(crate::worker::agent::application_batch::execute(&steps, |step| {
                                                    let current_ceiling = application_settings.blocking_read().computer_use.clone();
                                                    let ceiling = &current_ceiling;
                                                    broker.require_writer_lease(&generation_for_call).map_err(|e|(e,false))?;
                                                    broker.preflight_application_step(step,ceiling).map_err(|e|(e,false))?;
                                                    let mut last_scroll = None;
                                                    match &step.action {
                                                        ComputerActionKind::UiInApplication {application,action} => {
                                                            broker.require_ui_application(&step.target,application).map_err(|e|(e,false))?;
                                                            broker.execute_ui_action(&step.target,action,ceiling).map_err(|e|(e,true))?;
                                                        }
                                                        ComputerActionKind::BackgroundInput {application,input,geometry} => { last_scroll = broker.execute_background_input(&step.target,application,input,geometry.as_ref(),ceiling,&generation_for_call).map_err(|e|(e,true))?; }
                                                        _ => unreachable!(),
                                                    }
                                                    broker.require_writer_lease(&generation_for_call).map_err(|e|(e,true))?;
                                                    Ok(last_scroll)
                                                }))
                                                };
                                                if background { run().map_err(crate::worker::agent::native_ui_identity::NativeExecutionError::maybe_started) } else { crate::worker::agent::native_ui_identity::run_guarded(run, move || {
                                                    guard_broker.require_writer_lease(&guard_generation)?;
                                                    #[cfg(target_os = "linux")]
                                                    guard_broker.require_linux_input_control(linux_input_control)?;
                                                    if guard_settings.blocking_read().computer_use != guard_ceiling {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                                                            message: "local Computer Use policy changed before native UI mutation".into(),
                                                            retryable: false, safe_for_model: true, error_code: None,
                                                        });
                                                    }
                                                    Ok(())
                                                }) }
                                            }).await;
                                            action_broker.release_writer_lease(&generation);
                                            let (class,message) = match result {
                                                Ok(Ok(result)) => result,
                                                Ok(Err(error)) => (error.result_class(),format!("Batch native execution stopped: {}. Read current state before replanning.",error.error.message)),
                                                Err(error) => (ComputerActionResultClass::OutcomeUnknown, format!("Batch worker interrupted: {error}. Effects may have occurred; remaining steps are not replayed. Read current UI before choosing a new operation.")),
                                            };
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
                                                request_id:payload.request_id,connection_id:payload.connection_id,
                                                completed:ComputerActionCompleted {work_id:plan.work_id,action_request_id:plan.action_request_id,execution_generation:generation,result:class,facts:vec![],message:Some(message),output:None},
                                            }));
                                            return;
                                        }
                                        let step = plan.actions.first().cloned().expect("preflight checked one action");
                                        #[cfg(target_os = "linux")]
                                        if matches!(&step.action, ComputerActionKind::WaylandOutputInput(_)) {
                                            let completed = crate::worker::agent::linux_desktop::output_input::execute(
                                                action_broker.clone(), application_settings.clone(), plan, linux_input_control,
                                            ).await;
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload { request_id: payload.request_id,
                                                    connection_id: payload.connection_id, completed },
                                            ));
                                            return;
                                        }
                                        if matches!(&step.action, ComputerActionKind::RawInput(_)) {
                                            let target = step.target.clone();
                                            let action = step.action.clone();
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let selected_display = selected_display.clone();
                                            let result = tokio::task::spawn_blocking(move || -> Result<_, desk_agent_protocol::AgentError> {
                                                let settings = application_settings.blocking_read();
                                                let ceiling = &settings.computer_use;
                                                broker.require_writer_lease(&generation_for_call)?;
                                                let result = match &action {
                                                    ComputerActionKind::RawInput(input) => broker.execute_raw_input(&target,input,ceiling,&selected_display)?,
                                                    _ => unreachable!(),
                                                };
                                                broker.require_writer_lease(&generation_for_call)?;
                                                Ok(result)
                                            })
                                            .await
                                            .map_err(|error| format!("input worker failed to join: {error}"))
                                            .and_then(|result| result.map_err(|error| error.message));
                                            action_broker.release_writer_lease(&generation);
                                            let (class, facts, message) = match result {
                                                Ok(result) => (
                                                    ComputerActionResultClass::ChangedButUnverified,
                                                    vec![ComputerActionStepFact {
                                                        index: 0,
                                                        changed: result.changed,
                                                        verified: false,
                                                        summary: result.summary,
                                                    }],
                                                    Some("Input events were dispatched. This is not confirmation of application state; read the target UI or screenshot before deciding completion.".to_string()),
                                                ),
                                                Err(reason) => (
                                                    ComputerActionResultClass::OutcomeUnknown,
                                                    vec![],
                                                    Some(reason),
                                                ),
                                            };
                                            let _ = action_writer.send(
                                                WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result: class,
                                                            facts,
                                                            message,
                                                            output: None,
                                                        },
                                                    },
                                                ),
                                            );
                                            return;
                                        }
                                        #[cfg(windows)]
                                        if desk_agent_protocol::computer_use::office_batch::is_pptx(&plan.adapter)
                                            || desk_agent_protocol::computer_use::office_batch::is_docx(&plan.adapter)
                                            || desk_agent_protocol::computer_use::office_batch::is_xlsx(&plan.adapter) {
                                            let completed = crate::worker::agent::windows_office_batch::execute_admitted(
                                                action_broker.clone(), plan.clone(), ceiling.clone(),
                                            ).await;
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload { request_id: payload.request_id,
                                                    connection_id: payload.connection_id, completed },
                                            ));
                                            return;
                                        }
                                        if matches!(
                                            &step.action,
                                            ComputerActionKind::SpreadsheetLive(_)
                                                | ComputerActionKind::DocumentLive(_)
                                                | ComputerActionKind::PresentationLive(_)
                                                | ComputerActionKind::SpreadsheetLiveBatch(_)
                                                | ComputerActionKind::DocumentLiveBatch(_)
                                                | ComputerActionKind::PresentationLiveBatch(_)
                                        ) {
                                            #[cfg(target_os = "macos")]
                                            let result = {
                                                let target = step.target.clone();
                                                let action = step.action.clone();
                                                let broker = action_broker.clone();
                                                let generation_for_call = generation.clone();
                                                let ceiling = ceiling.clone();
                                                tokio::task::spawn_blocking(move || -> Result<_, desk_agent_protocol::AgentError> {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    // Recheck the lease right before the native
                                                    // write as well: user input between target
                                                    // verification and the write must stop it.
                                                    let result = broker.execute_iwork_action(
                                                        &target,
                                                        &action,
                                                        &ceiling,
                                                        &|| broker.require_writer_lease(&generation_for_call).map(|_| ()),
                                                    )?;
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    Ok(result)
                                                })
                                                .await
                                                .map_err(|error| format!("iWork semantic action worker failed to join: {error}"))
                                                .and_then(|result| result.map_err(|error| error.message))
                                            };
                                            #[cfg(not(target_os = "macos"))]
                                            let result: Result<crate::worker::agent::computer_use_broker::SemanticActionResult, String> =
                                                Err("the live document adapter is unavailable on this platform".into());
                                            action_broker.release_writer_lease(&generation);
                                            let (class, facts, message, output) = match result {
                                                Ok(result) => (
                                                    if result.verified {
                                                        ComputerActionResultClass::Verified
                                                    } else {
                                                        ComputerActionResultClass::ChangedButUnverified
                                                    },
                                                    vec![ComputerActionStepFact {
                                                        index: 0,
                                                        changed: result.changed,
                                                        verified: result.verified,
                                                        summary: result.summary,
                                                    }],
                                                    Some(if result.verified {
                                                        "iWork action completed with exact semantic read-back".to_string()
                                                    } else {
                                                        "iWork changed the document but exact semantic read-back was unavailable".to_string()
                                                    }),
                                                    result.output,
                                                ),
                                                Err(reason) => (
                                                    ComputerActionResultClass::OutcomeUnknown,
                                                    vec![],
                                                    Some(reason),
                                                    None,
                                                ),
                                            };
                                            let _ = action_writer.send(
                                                WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result: class,
                                                            facts,
                                                            message,
                                                            output,
                                                        },
                                                    },
                                                ),
                                            );
                                            return;
                                        }
                                        if let ComputerActionKind::Browser(request) = &step.action {
                                            let mut mutation_may_have_started = matches!(
                                                &request.action,
                                                BrowserAction::OpenPage { .. }
                                                    | BrowserAction::NavigatePage { .. }
                                                    | BrowserAction::FillForm { .. }
                                                    | BrowserAction::UploadFile { .. }
                                                    | BrowserAction::ActivateElement { .. }
                                            );
                                            let lease_valid = action_broker
                                                .require_writer_lease(&generation)
                                                .map_err(|error| error.message);
                                            let result = match lease_valid {
                                                Ok(_) => match action_broker
                                                    .execute_browser_action(&step.target, request, &generation)
                                                    .await
                                                    .map_err(|error| {
                                                        mutation_may_have_started &= error.may_have_started();
                                                        error.model_message().to_string()
                                                    }) {
                                                    Ok(result) => action_broker
                                                        .require_writer_lease(&generation)
                                                        .map(|_| result)
                                                        .map_err(|error| error.message),
                                                    Err(reason) => Err(reason),
                                                },
                                                Err(reason) => {
                                                    mutation_may_have_started = false;
                                                    Err(reason)
                                                },
                                            };
                                            action_broker.release_writer_lease(&generation);
                                            let (class, facts, message, output) = match result {
                                                Ok(result) => {
                                                    let (class, changed, verified, summary, message) = (
                                                        ComputerActionResultClass::Verified,
                                                        mutation_may_have_started,
                                                        true,
                                                        if mutation_may_have_started {
                                                            "browser action completed with bounded semantic read-back"
                                                        } else {
                                                            "browser observation completed with bounded semantic projection"
                                                        },
                                                        "browser adapter returned a typed, page-bound result",
                                                    );
                                                    (
                                                        class,
                                                        vec![ComputerActionStepFact {
                                                            index: 0,
                                                            changed,
                                                            verified,
                                                            summary: summary.into(),
                                                        }],
                                                        Some(message.into()),
                                                        Some(ComputerActionOutput::Browser(result)),
                                                    )
                                                }
                                                Err(reason) => (
                                                    if mutation_may_have_started {
                                                        ComputerActionResultClass::OutcomeUnknown
                                                    } else {
                                                        ComputerActionResultClass::Failed
                                                    },
                                                    vec![],
                                                    Some(reason),
                                                    None,
                                                ),
                                            };
                                            let _ = action_writer.send(
                                                WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result: class,
                                                            facts,
                                                            message,
                                                            output,
                                                        },
                                                    },
                                                ),
                                            );
                                            return;
                                        }
                                        if let ComputerActionKind::Communication(request) = &step.action {
                                            let lease_valid = action_broker
                                                .require_writer_lease(&generation)
                                                .map_err(|error| error.message);
                                            let result = match lease_valid {
                                                Ok(_) => action_broker
                                                    .execute_outlook_new_handoff(&step.target, request)
                                                    .map_err(|error| error.message),
                                                Err(reason) => Err(reason),
                                            };
                                            action_broker.release_writer_lease(&generation);
                                            let (class, facts, message, output) = match result {
                                                Ok(handoff) => (
                                                    ComputerActionResultClass::ChangedButUnverified,
                                                    vec![ComputerActionStepFact {
                                                        index: 0,
                                                        changed: true,
                                                        verified: false,
                                                        summary: "Outlook (new) accepted a bounded mailto compose handoff; fields were not semantically read back and the user must review and send manually".into(),
                                                    }],
                                                    Some("HandedOffToUser: Outlook (new) compose was opened without AI send authority".into()),
                                                    Some(ComputerActionOutput::CommunicationHandoff(handoff)),
                                                ),
                                                Err(reason) => (
                                                    ComputerActionResultClass::OutcomeUnknown,
                                                    vec![],
                                                    Some(reason),
                                                    None,
                                                ),
                                            };
                                            let _ = action_writer.send(
                                                WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result: class,
                                                            facts,
                                                            message,
                                                            output,
                                                        },
                                                    },
                                                ),
                                            );
                                            return;
                                        }
                                        if let ComputerActionKind::DocumentConversion(action) = step.action.clone() {
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let receipt = match crate::worker::agent::document_conversion::acquire_slot().await {
                                                Ok(permit) => {
                                                    crate::worker::agent::computer_use_writer::spawn_writer_task(
                                                        broker.clone(),
                                                        generation.clone(),
                                                        move || {
                                                            let _permit = permit;
                                                            crate::worker::agent::document_conversion::convert_and_publish(
                                                                &action,
                                                                || broker.require_writer_lease(&generation_for_call).map(|_| ()),
                                                            )
                                                        },
                                                    )
                                                    .await
                                                    .unwrap_or_else(|error| {
                                                        (
                                                            ComputerActionResultClass::OutcomeUnknown,
                                                            vec![],
                                                            Some(format!("document conversion worker failed to join: {error}; inspect the destination before retrying")),
                                                            None,
                                                        )
                                                    })
                                                }
                                                Err(error) => (
                                                    ComputerActionResultClass::Failed,
                                                    vec![],
                                                    Some(error.message),
                                                    None,
                                                ),
                                            };
                                            action_broker.release_writer_lease(&generation);
                                            let (result, facts, message, output) = receipt;
                                            let _ = action_writer.send(
                                                WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result,
                                                            facts,
                                                            message,
                                                            output,
                                                        },
                                                    },
                                                ),
                                            );
                                            return;
                                        }
                                        if matches!(step.action, ComputerActionKind::File(FilePatchAction::RestoreChanges { .. })) {
                                            let recovery = crate::worker::exec_snapshot::ActionRecovery {
                                                binding: payload.file_recovery.clone(),
                                                data_root: action_data_root.clone(),
                                                quota: file_recovery_quota.clone(),
                                                device: plan.device_id.clone(),
                                                owner: plan.approved_actor_id.clone(),
                                                operation_id: format!("{}:{}", plan.work_id, plan.action_request_id),
                                                generation: generation.clone(),
                                            };
                                            let target = step.target.clone();
                                            let ComputerActionKind::File(action) = step.action.clone() else { unreachable!() };
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let result = crate::worker::agent::computer_use_writer::spawn_writer_task(
                                                broker.clone(), generation.clone(), move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    crate::worker::exec_snapshot::restore_changes(
                                                        recovery, &target, &action,
                                                        || broker.require_writer_lease(&generation_for_call).map(|_| ()),
                                                    )
                                                }).await;
                                            let (class, facts, message, output) = match result {
                                                Ok(Ok(output)) => {
                                                    let summary = crate::worker::exec_snapshot::restore_summary(&output);
                                                    let verified = output.verified();
                                                    let changed = output.file_changes.snapshot == desk_agent_protocol::exec::ExecSnapshotOutcome::Taken;
                                                    (
                                                        if verified { ComputerActionResultClass::Verified } else { ComputerActionResultClass::OutcomeUnknown },
                                                        vec![ComputerActionStepFact { index: 0, changed, verified, summary: summary.clone() }],
                                                        Some(summary), Some(ComputerActionOutput::RestoreChanges(output)),
                                                    )
                                                }
                                                Ok(Err(error)) => (ComputerActionResultClass::Failed, vec![], Some(error.message), None),
                                                Err(_) => (ComputerActionResultClass::OutcomeUnknown, vec![], Some("Restore worker ended without a verified receipt; do not retry automatically".into()), None),
                                            };
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
                                                request_id: payload.request_id, connection_id: payload.connection_id,
                                                completed: ComputerActionCompleted { work_id: plan.work_id, action_request_id: plan.action_request_id,
                                                    execution_generation: generation, result: class, facts, message, output },
                                            }));
                                            return;
                                        }
                                        if desk_diagnose_core::provider_preflight::text_file::is_text_mutation(&step.action) {
                                            let quota = file_recovery_quota.clone();
                                            let recovery_binding = (payload.file_recovery.clone(), action_data_root.clone(),
                                                plan.device_id.clone(), plan.approved_actor_id.clone(),
                                                format!("{}:{}", plan.work_id, plan.action_request_id), generation.clone());
                                            let target = step.target.clone();
                                            let ComputerActionKind::File(action) = step.action.clone() else { unreachable!() };
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let result = crate::worker::agent::computer_use_writer::spawn_writer_task(
                                                broker.clone(), generation.clone(), move || {
                                                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                                                {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    let (binding, data_root, device, owner, operation_id, generation) = recovery_binding;
                                                    let (Some(binding), Some(data_root)) = (binding, data_root) else {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                                                            message: "Trusted conversation backup context is unavailable; file was not changed".into(),
                                                            retryable: false, safe_for_model: true, error_code: None,
                                                        });
                                                    };
                                                    let os_user = crate::file_recovery_service::platform_user::current().map_err(|_| desk_agent_protocol::AgentError {
                                                        kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                                                        message: "Backup execution user is unavailable; file was not changed".into(),
                                                        retryable: false, safe_for_model: true, error_code: None,
                                                    })?;
                                                    if binding.os_user != os_user {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                                                            message: "Backup execution user changed after registration; file was not changed".into(),
                                                            retryable: false, safe_for_model: true, error_code: None,
                                                        });
                                                    }
                                                    let recovery_context = crate::worker::agent::file_reference_store::text_mutation::RecoveryContext {
                                                        #[cfg(test)]
                                                        _test_data: None,
                                                        execution_epoch: binding.execution_epoch,
                                                        data_root, quota: Some(quota), scope: desk_file_recovery::Scope {
                                                            authority: binding.authority, device, owner,
                                                            os_user,
                                                        }, conversation_id: binding.conversation_id, operation_id, generation,
                                                    };
                                                    crate::worker::agent::file_reference_store::text_mutation::execute(
                                                        &target, &action, &recovery_context,
                                                        || broker.require_writer_lease(&generation_for_call).map(|_| ()),
                                                    )
                                                }
                                                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                                                {
                                                    let _ = (target, action, broker, generation_for_call, recovery_binding);
                                                    Err::<(desk_agent_protocol::computer_use::TextFileMutationOutput, &'static str), _>(desk_agent_protocol::AgentError {
                                                        kind: desk_agent_protocol::AgentErrorKind::UnsupportedCapability,
                                                        message: "Native text mutation is not implemented on this platform".into(),
                                                        retryable: false, safe_for_model: true, error_code: None,
                                                    })
                                                }
                                            }).await;
                                            let (class, facts, message, output) = match result {
                                                Ok(Ok((output, message))) => (
                                                    if output.verified { ComputerActionResultClass::Verified } else { ComputerActionResultClass::OutcomeUnknown },
                                                    vec![ComputerActionStepFact { index: 0, changed: true, verified: output.verified, summary: message.into() }],
                                                    Some(message.into()), Some(ComputerActionOutput::TextFileMutation(output)),
                                                ),
                                                Ok(Err(error)) => (
                                                    if error.kind == desk_agent_protocol::AgentErrorKind::VersionConflict { ComputerActionResultClass::VersionConflict } else { ComputerActionResultClass::Failed },
                                                    vec![], Some(error.message), None,
                                                ),
                                                Err(_) => (ComputerActionResultClass::OutcomeUnknown, vec![], Some("Text worker ended without a verified receipt; do not retry automatically".into()), None),
                                            };
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
                                                request_id: payload.request_id, connection_id: payload.connection_id,
                                                completed: ComputerActionCompleted { work_id: plan.work_id, action_request_id: plan.action_request_id,
                                                    execution_generation: generation, result: class, facts, message, output },
                                            }));
                                            return;
                                        }
                                        if let ComputerActionKind::File(FilePatchAction::CreateTextArtifact { file_name, content_utf8 }) = &step.action {
                                            let recovery = crate::worker::exec_snapshot::ActionRecovery {
                                                binding: payload.file_recovery.clone(), data_root: action_data_root.clone(), quota: file_recovery_quota.clone(),
                                                device: plan.device_id.clone(), owner: plan.approved_actor_id.clone(), operation_id: format!("{}:{}", plan.work_id, plan.action_request_id), generation: generation.clone(),
                                            };
                                            let target = step.target.clone();
                                            let name = file_name.clone();
                                            let content = content_utf8.clone();
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let created = crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                                                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                                                {
                                                    let context = recovery.context()?;
                                                    crate::worker::agent::file_reference_store::publication::create_recoverable(&target, &name, &content, &context, || broker.require_writer_lease(&generation_for_call).map(|_| ()))
                                                }
                                                #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
                                                { let _ = (recovery, target, name, content, broker, generation_for_call);
                                                  Err(crate::worker::agent::file_reference_store::publication::Failure { class: ComputerActionResultClass::Failed, message: "Recoverable text creation is unavailable on this platform".into() }) }
                                            }).await;
                                            let (result,facts,message,output) = match created {
                                                Ok(Ok(receipt)) => receipt,
                                                Ok(Err(failure)) => (failure.class, vec![], Some(failure.message), None),
                                                Err(_) => (ComputerActionResultClass::OutcomeUnknown, vec![], Some("Creation worker ended without a verified receipt".into()), None),
                                            };
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
                                                request_id: payload.request_id, connection_id: payload.connection_id,
                                                completed: ComputerActionCompleted { work_id: plan.work_id, action_request_id: plan.action_request_id, execution_generation: generation, result, facts, message, output },
                                            }));
                                            return;
                                        }
                                        if let ComputerActionKind::File(FilePatchAction::MaterializeSkillBundle {
                                            skill_name,
                                            version,
                                            bundle_sha256,
                                            file_count,
                                            asset_count,
                                            total_bytes,
                                            ..
                                        }) = &step.action
                                        {
                                            let Some(staged_bytes) = action_broker.staged_payloads.take_ready(
                                                &plan.work_id,
                                                &plan.action_request_id,
                                                &generation,
                                                bundle_sha256,
                                            ) else {
                                                action_broker.release_writer_lease(&generation);
                                                let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                                                    ComputerActionCompletedPayload {
                                                        request_id: payload.request_id,
                                                        connection_id: payload.connection_id,
                                                        completed: ComputerActionCompleted {
                                                            work_id: plan.work_id,
                                                            action_request_id: plan.action_request_id,
                                                            execution_generation: generation,
                                                            result: ComputerActionResultClass::DefinitelyNotStarted,
                                                            facts: vec![],
                                                            message: Some("staged skill bundle payload is missing or expired".into()),
                                                            output: None,
                                                        },
                                                    },
                                                ));
                                                return;
                                            };
                                            let target = step.target.clone();
                                            let skill_name = skill_name.clone();
                                            let version = *version;
                                            let expected_sha = bundle_sha256.clone();
                                            let expected_files = *file_count;
                                            let expected_assets = *asset_count;
                                            let expected_bytes = *total_bytes;
                                            let broker = action_broker.clone();
                                            let generation_for_call = generation.clone();
                                            let materialized = crate::worker::agent::computer_use_writer::spawn_writer_task(
                                                broker.clone(),
                                                generation.clone(),
                                                move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    Ok::<_, crate::worker::agent::file_reference_store::publication::Failure>(
                                                        crate::worker::agent::file_reference_store::skill_bundle::materialize(
                                                            &target,
                                                            &skill_name,
                                                            version,
                                                            &expected_sha,
                                                            expected_files,
                                                            expected_assets,
                                                            expected_bytes,
                                                            &staged_bytes,
                                                        ),
                                                    )
                                                },
                                            )
                                            .await;
                                            action_broker.release_writer_lease(&generation);
                                            let (result, facts, message, output) = match materialized {
                                                Ok(Ok(receipt)) => receipt,
                                                Ok(Err(failure)) => (failure.class, vec![], Some(failure.message), None),
                                                Err(_) => (
                                                    ComputerActionResultClass::OutcomeUnknown,
                                                    vec![],
                                                    Some("Materialization worker ended without a verified receipt".into()),
                                                    None,
                                                ),
                                            };
                                            let _ = action_writer.send(WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    completed: ComputerActionCompleted {
                                                        work_id: plan.work_id,
                                                        action_request_id: plan.action_request_id,
                                                        execution_generation: generation,
                                                        result,
                                                        facts,
                                                        message,
                                                        output,
                                                    },
                                                },
                                            ));
                                            return;
                                        }
                                        let result = match step.action {
                                            ComputerActionKind::File(
                                                FilePatchAction::CreateSpreadsheetArtifact {
                                                    preview_id,
                                                    file_name,
                                                },
                                            ) => {
                                                let target = step.target;
                                                let broker = action_broker.clone();
                                                let generation_for_call = generation.clone();
                                                crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    if !file_name.to_ascii_lowercase().ends_with(".xlsx") {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                            message: "spreadsheet artifact name must end in .xlsx".into(),
                                                            retryable: false,
                                                            safe_for_model: true,
                                                            error_code: None,
                                                        }.into());
                                                    }
                                                    let bytes = crate::worker::agent::spreadsheet_file::materialize_preview_xlsx(&preview_id)?;
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                                                        &target,
                                                        &file_name,
                                                        &bytes,
                                                    )
                                                })
                                                .await
                                                .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("spreadsheet artifact worker failed to join: {error}")))
                                                .flatten()
                                                .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"))
                                            }
                                            ComputerActionKind::File(
                                                FilePatchAction::CreateSpreadsheetFormulaArtifact {
                                                    preview_id,
                                                    file_name,
                                                    target_cell,
                                                    formula,
                                                    locale,
                                                    formula_policy_digest_sha256,
                                                },
                                            ) => {
                                                let target = step.target;
                                                let broker = action_broker.clone();
                                                let generation_for_call = generation.clone();
                                                crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    if !file_name.to_ascii_lowercase().ends_with(".xlsx") {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                            message: "spreadsheet formula artifact name must end in .xlsx".into(),
                                                            retryable: false,
                                                            safe_for_model: true,
                                                            error_code: None,
                                                        }.into());
                                                    }
                                                    let bytes = crate::worker::agent::spreadsheet_file::materialize_preview_formula_xlsx(
                                                        &preview_id,
                                                        &target_cell,
                                                        &formula,
                                                        &locale,
                                                        &formula_policy_digest_sha256,
                                                    )?;
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                                                        &target,
                                                        &file_name,
                                                        &bytes,
                                                    )
                                                })
                                                .await
                                                .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("spreadsheet formula artifact worker failed to join: {error}")))
                                                .flatten()
                                                .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"))
                                            }
                                            ComputerActionKind::File(
                                                FilePatchAction::CreateWordReportArtifact {
                                                    preview_id,
                                                    file_name,
                                                    title,
                                                    web_sources,
                                                },
                                            ) => {
                                                let target = step.target;
                                                let broker = action_broker.clone();
                                                let generation_for_call = generation.clone();
                                                crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    if !file_name.to_ascii_lowercase().ends_with(".docx") {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                            message: "Word report artifact name must end in .docx".into(),
                                                            retryable: false,
                                                            safe_for_model: true,
                                                            error_code: None,
                                                        }.into());
                                                    }
                                                    let bytes = crate::worker::agent::spreadsheet_file::materialize_preview_docx(
                                                        &preview_id,
                                                        &title,
                                                        &web_sources,
                                                    )?;
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                                                        &target,
                                                        &file_name,
                                                        &bytes,
                                                    )
                                                })
                                                .await
                                                .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("Word report artifact worker failed to join: {error}")))
                                                .flatten()
                                                .map(|artifact| (artifact, "application/vnd.openxmlformats-officedocument.wordprocessingml.document"))
                                            }
                                            ComputerActionKind::File(
                                                FilePatchAction::CreateLocalCommunicationDraftArtifact {
                                                    file_name,
                                                    draft,
                                                },
                                            ) => {
                                                let target = step.target;
                                                let broker = action_broker.clone();
                                                let generation_for_call = generation.clone();
                                                crate::worker::agent::computer_use_writer::spawn_writer_task(broker.clone(), generation.clone(), move || {
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    if !file_name
                                                        .to_ascii_lowercase()
                                                        .ends_with(".draft.txt")
                                                    {
                                                        return Err(desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                            message: "local communication draft name must end in .draft.txt".into(),
                                                            retryable: false,
                                                            safe_for_model: true,
                                                            error_code: None,
                                                        }.into());
                                                    }
                                                    let bytes = desk_diagnose_core::communication::render_local_draft_text(&draft)
                                                        .map_err(|error| desk_agent_protocol::AgentError {
                                                            kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                            message: format!("invalid local communication draft: {error}"),
                                                            retryable: false,
                                                            safe_for_model: true,
                                                            error_code: None,
                                                        })?;
                                                    broker.require_writer_lease(&generation_for_call)?;
                                                    crate::worker::agent::file_reference_store::publication::create_binary_artifact(
                                                        &target,
                                                        &file_name,
                                                        &bytes,
                                                    )
                                                })
                                                .await
                                                .map_err(|error| crate::worker::agent::file_reference_store::publication::Failure::unknown(format!("local communication draft worker failed to join: {error}")))
                                                .flatten()
                                                .map(|artifact| (artifact, "text/plain;charset=utf-8"))
                                            }
                                            _ => Err("only create-new text, local communication draft, retained-preview XLSX/formula-XLSX, and retained-preview DOCX artifacts are enabled in this slice".to_string().into()),
                                        };
                                        action_broker.release_writer_lease(&generation);
                                        let (class, facts, message, output) = crate::worker::agent::file_reference_store::publication::receipt(result);
                                        let _ = action_writer.send(
                                            WorkerToService::ComputerActionCompleted(
                                                ComputerActionCompletedPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    completed: ComputerActionCompleted {
                                                        work_id: plan.work_id,
                                                        action_request_id: plan.action_request_id,
                                                        execution_generation: generation,
                                                        result: class,
                                                        facts,
                                                        message,
                                                        output,
                                                    },
                                                },
                                            ),
                                        );
                                    });
                                }
                                ServiceToWorker::ComputerActionCancel(payload) => {
                                    computer_use_broker
                                        .staged_payloads
                                        .discard_generation(&payload.cancel.execution_generation);
                                    // An action still waiting for its monitor has no
                                    // writer lease yet; it is cancelled where it waits.
                                    let requested = cold_start_waits
                                        .cancel(&payload.cancel, &payload.approved_actor_id)
                                        || computer_use_broker.cancel_writer_lease(
                                            &payload.cancel,
                                            &payload.approved_actor_id,
                                        );
                                    let state = ComputerActionStateReport {
                                        work_id: payload.cancel.work_id,
                                        action_request_id: payload.cancel.action_request_id,
                                        execution_generation: payload.cancel.execution_generation,
                                        phase: if requested { ComputerActionPhase::CancelRequested } else { ComputerActionPhase::OutcomeUnknown },
                                        result: if requested { None } else { Some(ComputerActionResultClass::OutcomeUnknown) },
                                    };
                                    let _ = writer_tx.send(
                                        WorkerToService::ComputerActionStateReported(
                                            ComputerActionStateReportedPayload {
                                                request_id: payload.request_id,
                                                connection_id: payload.connection_id,
                                                state,
                                            },
                                        ),
                                    );
                                }
                                ServiceToWorker::ComputerActionStateQuery(payload) => {
                                    let state = ComputerActionStateReport {
                                        work_id: payload.query.work_id,
                                        action_request_id: payload.query.action_request_id,
                                        execution_generation: payload.query.execution_generation,
                                        phase: ComputerActionPhase::OutcomeUnknown,
                                        result: Some(ComputerActionResultClass::OutcomeUnknown),
                                    };
                                    let _ = writer_tx.send(
                                        WorkerToService::ComputerActionStateReported(
                                            ComputerActionStateReportedPayload {
                                                request_id: payload.request_id,
                                                connection_id: payload.connection_id,
                                                state,
                                            },
                                        ),
                                    );
                                }
                                ServiceToWorker::ExecPlan(payload) => {
                                    info!(
                                        "Worker received ExecPlan req={} template={} conn={:?}",
                                        payload.request_id,
                                        payload.plan.template_id,
                                        payload.connection_id,
                                    );
                                    // Execute off the IPC loop so a slow command
                                    // (up to its timeout) never stalls heartbeats
                                    // or other commands. The result rides the same
                                    // `writer_tx`; execution failures travel inside
                                    // the `AgentOutcome`, not the transport.
                                    let writer_tx = writer_tx.clone();
                                    // Register before the execution starts, so a
                                    // cancel racing the spawn still finds it.
                                    let (cancel, registration) =
                                        exec_registry.register(&payload.plan.execution_generation);
                                    // Both background commands and foreground commands promoted
                                    // to background stay readable while they run.
                                    let output = Arc::new(
                                        crate::worker::exec_output::ExecOutputBuffer::new(
                                            payload.secrets.clone(),
                                        ),
                                    );
                                    exec_registry.attach_output(
                                        &payload.plan.execution_generation,
                                        Arc::clone(&output),
                                    );
                                    let output = Some(output);
                                    let snapshots = exec_snapshots.clone();
                                    let sandbox = Arc::clone(&exec_sandbox);
                                    tokio::spawn(async move {
                                        // Held for the whole run; dropping it
                                        // deregisters however the command ends.
                                        let _registration = registration;
                                        // Report progress for as long as the
                                        // command runs, so an upstream watching a
                                        // long command never has to infer from
                                        // silence whether it is still alive.
                                        let heartbeat = {
                                            let tx = writer_tx.clone();
                                            let request_id = payload.request_id.clone();
                                            let connection_id = payload.connection_id.clone();
                                            tokio::spawn(async move {
                                                let started = std::time::Instant::now();
                                                let mut ticker = tokio::time::interval(
                                                    EXEC_HEARTBEAT_INTERVAL,
                                                );
                                                // The first tick completes at once;
                                                // the execution has only just begun,
                                                // and the spawn report already said so.
                                                ticker.tick().await;
                                                loop {
                                                    ticker.tick().await;
                                                    let beat = ExecHeartbeatPayload {
                                                        request_id: request_id.clone(),
                                                        connection_id: connection_id.clone(),
                                                        running_ms: started
                                                            .elapsed()
                                                            .as_millis()
                                                            .min(u64::MAX as u128)
                                                            as u64,
                                                    };
                                                    if tx
                                                        .send(WorkerToService::ExecHeartbeat(beat))
                                                        .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                            })
                                        };
                                        // Report the spawn as soon as it is known,
                                        // ahead of the result: the daemon reserved
                                        // this execution and needs to know it is
                                        // actually running (and how to reclaim it)
                                        // without waiting for the command to end.
                                        let spawn_tx = writer_tx.clone();
                                        let spawn_request_id = payload.request_id.clone();
                                        let spawn_connection_id = payload.connection_id.clone();
                                        // Snapshot roots are scanned before the
                                        // spawn and after the command ends; the
                                        // scans are not part of its timeout.
                                        let mut outcome = snapshots
                                            .run(&payload.plan, payload.file_recovery.clone(), &sandbox, |started, launch| {
                                                crate::worker::exec::execute_plan_with_output(
                                                    &payload.plan,
                                                    &payload.secrets,
                                                    launch,
                                                    move |report| {
                                                        if matches!(report, desk_ipc_protocol::message::ExecSpawnReport::Started { .. }) {
                                                            started.store(true, std::sync::atomic::Ordering::Release);
                                                        }
                                                        if spawn_tx
                                                            .send(WorkerToService::ExecSpawnReport(
                                                                ExecSpawnReportPayload {
                                                                    request_id: spawn_request_id,
                                                                    connection_id: spawn_connection_id,
                                                                    report,
                                                                },
                                                            ))
                                                            .is_err()
                                                        {
                                                            warn!(
                                                                "writer task closed; dropping ExecSpawnReport"
                                                            );
                                                        }
                                                    },
                                                    Some(cancel.subscribe()),
                                                    output,
                                                )
                                            })
                                            .await;
                                        // Nothing is still running to report on.
                                        heartbeat.abort();
                                        // A changed path naming a secret value
                                        // must not leave the worker either.
                                        crate::worker::exec_secrets::scrub_file_changes(
                                            &mut outcome,
                                            &payload.secrets,
                                        );
                                        let result = desk_agent_protocol::exec::ExecResultPayload {
                                            exec_request_id: payload.plan.exec_request_id,
                                            outcome,
                                        };
                                        if writer_tx
                                            .send(WorkerToService::ExecutionCompleted(
                                                ExecResultIpcPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    result,
                                                    // Echo the ledger key back so
                                                    // the daemon can attribute the
                                                    // completion to the operator.
                                                    audit_source_request_id: payload
                                                        .audit_source_request_id,
                                                },
                                            ))
                                            .is_err()
                                        {
                                            warn!("writer task closed; dropping ExecutionCompleted");
                                        }
                                    });
                                }
                                ServiceToWorker::ExecPtyStart(payload) => {
                                    info!(
                                        "Worker received ExecPtyStart req={} template={} stream={} target={} registration_generation={} worker_incarnation={}",
                                        payload.request_id,
                                        payload.plan.template_id,
                                        payload.stream_id,
                                        payload.session_target_id,
                                        payload.registration_generation,
                                        payload.worker_incarnation,
                                    );
                                    let binding_matches = payload.session_target_id
                                        == exec_session_target_id
                                        && payload.registration_generation
                                            == exec_registration_generation
                                        && payload.worker_incarnation == exec_worker_incarnation
                                        && payload.plan.execution_generation == payload.request_id;
                                    if !binding_matches {
                                        let message = "PTY dispatch session binding is stale";
                                        let _ = writer_tx.send(WorkerToService::ExecSpawnReport(
                                            ExecSpawnReportPayload {
                                                request_id: payload.request_id.clone(),
                                                connection_id: payload.connection_id.clone(),
                                                report: desk_ipc_protocol::message::ExecSpawnReport::Failed {
                                                    reason: message.to_string(),
                                                },
                                            },
                                        ));
                                        let result = desk_agent_protocol::exec::ExecResultPayload {
                                            exec_request_id: payload.plan.exec_request_id,
                                            outcome: AgentOutcome::Err(desk_agent_protocol::AgentError {
                                                kind: desk_agent_protocol::AgentErrorKind::InvalidInput,
                                                message: message.to_string(),
                                                retryable: false,
                                                safe_for_model: true,
                                                error_code: None,
                                            }),
                                        };
                                        let _ = writer_tx.send(WorkerToService::ExecutionCompleted(
                                            ExecResultIpcPayload {
                                                request_id: payload.request_id,
                                                connection_id: payload.connection_id,
                                                result,
                                                audit_source_request_id: payload.audit_source_request_id,
                                            },
                                        ));
                                        continue;
                                    }

                                    let writer_tx = writer_tx.clone();
                                    let event_sender = Arc::clone(&event_tx);
                                    let registry = exec_registry.clone();
                                    let session_target_id = exec_session_target_id.clone();
                                    let registration_generation = exec_registration_generation;
                                    let worker_incarnation = exec_worker_incarnation;
                                    let (cancel, registration) =
                                        registry.register(&payload.plan.execution_generation);
                                    let snapshots = exec_snapshots.clone();
                                    let sandbox = Arc::clone(&exec_sandbox);
                                    tokio::spawn(async move {
                                        let _registration = registration;
                                        let heartbeat = {
                                            let tx = writer_tx.clone();
                                            let request_id = payload.request_id.clone();
                                            let connection_id = payload.connection_id.clone();
                                            tokio::spawn(async move {
                                                let started = std::time::Instant::now();
                                                let mut ticker = tokio::time::interval(
                                                    EXEC_HEARTBEAT_INTERVAL,
                                                );
                                                ticker.tick().await;
                                                loop {
                                                    ticker.tick().await;
                                                    if tx
                                                        .send(WorkerToService::ExecHeartbeat(
                                                            ExecHeartbeatPayload {
                                                                request_id: request_id.clone(),
                                                                connection_id: connection_id.clone(),
                                                                running_ms: started
                                                                    .elapsed()
                                                                    .as_millis()
                                                                    .min(u64::MAX as u128)
                                                                    as u64,
                                                            },
                                                        ))
                                                        .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                            })
                                        };
                                        let spawn_tx = writer_tx.clone();
                                        let spawn_request_id = payload.request_id.clone();
                                        let spawn_connection_id = payload.connection_id.clone();
                                        let outcome = snapshots
                                            .run(&payload.plan, payload.file_recovery.clone(), &sandbox, |started, launch| {
                                                crate::worker::exec_pty::execute_pty_plan_cancellable(
                                                    &payload.plan,
                                                    launch,
                                                    payload.exec_pty,
                                                    payload.exec_pty_elevation,
                                                    payload.stream_id.clone(),
                                                    session_target_id,
                                                    registration_generation,
                                                    worker_incarnation,
                                                    registry,
                                                    cancel.subscribe(),
                                                    event_sender,
                                                    move |report| {
                                                        if matches!(report, desk_ipc_protocol::message::ExecSpawnReport::Started { .. }) {
                                                            started.store(true, std::sync::atomic::Ordering::Release);
                                                        }
                                                        if spawn_tx
                                                            .send(WorkerToService::ExecSpawnReport(
                                                                ExecSpawnReportPayload {
                                                                    request_id: spawn_request_id,
                                                                    connection_id: spawn_connection_id,
                                                                    report,
                                                                },
                                                            ))
                                                            .is_err()
                                                        {
                                                            warn!("writer task closed; dropping PTY ExecSpawnReport");
                                                        }
                                                    },
                                                )
                                            })
                                            .await;
                                        heartbeat.abort();
                                        let result = desk_agent_protocol::exec::ExecResultPayload {
                                            exec_request_id: payload.plan.exec_request_id,
                                            outcome,
                                        };
                                        if writer_tx
                                            .send(WorkerToService::ExecutionCompleted(
                                                ExecResultIpcPayload {
                                                    request_id: payload.request_id,
                                                    connection_id: payload.connection_id,
                                                    result,
                                                    audit_source_request_id: payload
                                                        .audit_source_request_id,
                                                },
                                            ))
                                            .is_err()
                                        {
                                            warn!("writer task closed; dropping PTY ExecutionCompleted");
                                        }
                                    });
                                }
                                ServiceToWorker::ExecPtyInput(frame) => {
                                    let generation = frame.execution_generation.clone();
                                    let stream_id = frame.stream_id.clone();
                                    let sequence = frame.sequence;
                                    let input_bytes = frame.data.len();
                                    if let Err(error) = pty_control_tx.try_send(
                                        crate::worker::exec_registry::PtyControlCommand::Input(frame),
                                    ) {
                                        let reason = match error {
                                            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                                                desk_agent_protocol::exec_pty::PtyCloseReason::SlowConsumer
                                            }
                                            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                                                desk_agent_protocol::exec_pty::PtyCloseReason::InternalError
                                            }
                                        };
                                        warn!(
                                            "PTY input control queue unavailable generation={} stream={} sequence={} input_bytes={} reason={:?}",
                                            generation, stream_id, sequence, input_bytes, reason
                                        );
                                        exec_registry.stop_pty(&generation, reason);
                                    }
                                }
                                ServiceToWorker::ExecPtyResize(frame) => {
                                    let generation = frame.execution_generation.clone();
                                    let stream_id = frame.stream_id.clone();
                                    let sequence = frame.sequence;
                                    if let Err(error) = pty_control_tx.try_send(
                                        crate::worker::exec_registry::PtyControlCommand::Resize(frame),
                                    ) {
                                        let reason = match error {
                                            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                                                desk_agent_protocol::exec_pty::PtyCloseReason::SlowConsumer
                                            }
                                            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                                                desk_agent_protocol::exec_pty::PtyCloseReason::InternalError
                                            }
                                        };
                                        warn!(
                                            "PTY resize control queue unavailable generation={} stream={} sequence={} reason={:?}",
                                            generation, stream_id, sequence, reason
                                        );
                                        exec_registry.stop_pty(&generation, reason);
                                    }
                                }
                                ServiceToWorker::ExecPtyCancel(frame) => {
                                    let generation = frame.execution_generation.clone();
                                    let stream_id = frame.stream_id.clone();
                                    let reason = frame.reason;
                                    let stopped = exec_registry.stop_pty_bound(
                                        &frame.execution_generation,
                                        &frame.stream_id,
                                        &frame.session_target_id,
                                        frame.registration_generation,
                                        frame.worker_incarnation,
                                        reason,
                                    );
                                    info!(
                                        "Worker received ExecPtyCancel generation={} stream={} reason={:?} stopped={}",
                                        generation, stream_id, reason, stopped
                                    );
                                }
                                ServiceToWorker::ExecCancel(ExecCancelPayload {
                                    execution_generation,
                                }) => {
                                    // Nothing to stop is the ordinary outcome of a
                                    // cancel that arrived just as the command
                                    // finished; the daemon answers from its ledger.
                                    let stopped = exec_registry.stop_pty(
                                        &execution_generation,
                                        desk_agent_protocol::exec_pty::PtyCloseReason::Cancelled,
                                    );
                                    info!(
                                        "Worker received ExecCancel generation={execution_generation} stopped={stopped}"
                                    );
                                }
                                ServiceToWorker::ReadExecOutput(request) => {
                                    // `None` once the execution is no longer
                                    // running here.
                                    let tail = exec_registry
                                        .read_output(&request.execution_generation, request.max_bytes);
                                    let _ = writer_tx.send(WorkerToService::ExecOutputRead(
                                        desk_ipc_protocol::message::ExecOutputReadPayload {
                                            request_id: request.request_id,
                                            execution_generation: request.execution_generation,
                                            tail,
                                        },
                                    ));
                                }
                            }
                        }
                        Some(None) => {
                            info!("IPC event transport closed by Service");
                            break;
                        }
                        None => {
                            info!("IPC reader task stopped");
                            break;
                        }
                    }
                }

                desk_msg = desk_rx.recv() => {
                    match desk_msg {
                        Some(DeskSessionMessage::Text(text)) => {
                            // Worker-emitted signaling reply (terminal
                            // output, manager queries, file/system info
                            // responses, error responses, ...). Every
                            // SignalingType the daemon needs to surface
                            // to the browser is shipped via a dedicated
                            // typed `WorkerToService::*` variant — error
                            // responses go through the SignalingError
                            // catch-all regardless of their original
                            // type. There is no opaque-envelope
                            // bridge fallback; unrouted text is logged
                            // + dropped inside the helper.
                            if let Some(payload) =
                                build_outbound_payload_from_desk_text(text.to_string())
                                && writer_tx.send(payload).is_err()
                            {
                                error!("IPC writer task died; exiting main loop");
                                break;
                            }
                        }
                        Some(DeskSessionMessage::Binary(_bin)) => {
                            warn!("DeskSession sent binary message, skipping IPC forward");
                        }
                        Some(DeskSessionMessage::Close) => {
                            info!("DeskSession requested close");
                            break;
                        }
                        Some(DeskSessionMessage::Ping(_)) | Some(DeskSessionMessage::Pong(_)) => {}
                        None => {
                            info!("DeskSession channel closed");
                            break;
                        }
                    }
                }

                Some(report) = desktop_change_rx.recv() => {
                    // A UAC prompt, the lock screen or the return to Default
                    // changes Computer Use readiness (observation needs the
                    // Default desktop): report it now rather than at the next
                    // 25 s tick. Repeats and re-reports do not wake it.
                    if report.changed {
                        computer_use_broker.notify_readiness_change();
                    }
                    let payload = WorkerToService::DesktopChanged(DesktopChangedPayload {
                        name: report.name,
                        restricted: report.restricted,
                        observed_tick_ms: report.observed_tick_ms,
                    });
                    if writer_tx.send(payload).is_err() {
                        error!("IPC writer task died; exiting main loop");
                        break;
                    }
                    // The daemon answers with `SetInteractiveRoute` when the
                    // report moves the session's interactive desktop.
                }

                // OS-driven display reconfiguration (resolution change,
                // monitor add/remove, primary swap). The broadcast does
                // not tell us *which* display changed, so refresh every
                // active connection's geometry — the read-side cost is
                // a single RwLock write per connection.
                Some(evt) = display_change_rx.recv() => {
                    info!(
                        "Display configuration change received (seq={}); refreshing input \
                         geometry for all connections",
                        evt.seq
                    );
                    // The OS display-change notification fires after every
                    // layout transition (exclusive enter/leave, virtual
                    // display attach, a user manually changing display
                    // settings, etc.). Logging the resulting layout here
                    // gives a per-event snapshot of what the OS reports
                    // right after each transition.
                    desk_virtual_display::log_active_displays_for_diagnostics(
                        &format!("display change seq={}", evt.seq),
                    );
                    refresh_geometry_after_display_change(
                        &input_dispatcher,
                        media_producer.as_deref(),
                    );
                    if let Some(producer) = media_producer.as_ref() {
                        let retried = producer.retry_blocked_video_after_display_change(
                            |connection_id, generation| {
                                input_dispatcher.set_connection_generation_if_present(
                                    connection_id,
                                    generation,
                                );
                            },
                        );
                        if retried > 0 {
                            info!(
                                "Display change seq={} restarted {} blocked video pipeline(s)",
                                evt.seq, retried
                            );
                        }
                    }
                    let build_desktop_name = init_payload.desktop_name.clone();
                    let has_tauri = init_payload.host_upstream_url.is_some();
                    match tokio::task::spawn_blocking(move || {
                        MediaProducer::build_capabilities(build_desktop_name.as_deref(), has_tauri)
                    }).await {
                        Ok(mut refreshed) => {
                            if worker_profile == WorkerProfile::RestrictedDesktop {
                                refreshed.audio_codecs.clear();
                                refreshed.audio_encoders.clear();
                                refreshed.audio_device_list.clear();
                                refreshed.has_tauri = false;
                            }
                            if writer_tx.send(WorkerToService::Capabilities(refreshed)).is_err() {
                                warn!("writer task closed; dropping display-change capabilities");
                            }
                        }
                        Err(error) => warn!("Display-change capability refresh failed: {error}"),
                    }
                }

                // The exclusive coordinator posts here after each
                // successful enter_exclusive /
                // leave_exclusive CDS batch. We run the same
                // `invalidate_capture_key + Stop/Start media` cycle
                // SetVirtualDisplayMode already does — WGC bound to
                // the now-stale HMONITOR keeps emitting frozen frames
                // otherwise. Modelled after the SetVirtualDisplayMode
                // arm above; the dedup + restart steps logic is the
                // same.
                Some(commit_evt) = exclusive_commit_rx.recv() => {
                    info!(
                        "ExclusiveCommit received ({:?}); restarting WGC capture for \
                         attached virtual display",
                        commit_evt,
                    );
                    let attached = vd_state.attached_display.clone();
                    if let Some(producer) = media_producer.as_ref() {
                        let producer_for_lookup = Arc::clone(producer);
                        let restart_steps: Vec<RestartStep> = select_wgc_restart_steps(
                            vd_state.restart_steps_for_attached(),
                            attached.as_deref(),
                            |id| producer_for_lookup.connection_capture_key(id),
                        );
                        if restart_steps.is_empty() {
                            info!(
                                "ExclusiveCommit({:?}): no WGC restart candidates \
                                 (attached={:?}, restart_steps=0)",
                                commit_evt, attached,
                            );
                        } else {
                            let keys_to_invalidate = dedup_capture_keys(
                                &restart_steps,
                                |id| producer.connection_capture_key(id),
                            );
                            for key in &keys_to_invalidate {
                                let evicted = producer.invalidate_capture_key(key);
                                info!(
                                    "ExclusiveCommit({:?}): invalidated capture key \
                                     backend={} device={} evicted={}",
                                    commit_evt, key.backend, key.device_name, evicted,
                                );
                            }
                            for step in restart_steps {
                                producer.stop_media(&StopMediaPayload {
                                    connection_id: step.connection_id.clone(),
                                    connection_epoch: step.active.connection_epoch.clone(),
                                });
                                let connection_id = step.connection_id.clone();
                                producer.start_media_with(step.active, |generation| {
                                    input_dispatcher.set_connection_generation_if_present(
                                        &connection_id,
                                        generation,
                                    );
                                });
                            }
                        }
                    }
                }
            }
        }

        // Order matters: stop the heartbeat task first so it doesn't keep
        // pushing into writer_tx, then shut down media-producer pipeline
        // threads (each one observes its `stop_flag` within one frame
        // tick and drops its `MediaSender`, which in turn lets the framed
        // writer task on the media pipe drain and exit). Finally drop our
        // own writer_tx and close queue admission explicitly. Background
        // operations may still retain sender clones; only messages already
        // queued at that boundary are drained before the forwarder exits.
        heartbeat_task.abort();
        // Whatever ended the loop, running commands are stopped first and
        // their completions reach the writer before it closes.
        exec_registry.cancel_all();
        input_dispatcher.shutdown();
        #[cfg(target_os = "linux")]
        drop(linux_turn_monitor);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        drop(file_recovery_maintenance);
        if let Some(task) = computer_use_readiness_task {
            task.abort();
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(control) = computer_use_input_monitor {
            computer_use_broker.install_input_window(None);
            control.shutdown().await;
        }
        #[cfg(target_os = "linux")]
        drop(linux_input_endpoint);
        #[cfg(target_os = "linux")]
        drop(computer_use_desktop_monitor);
        #[cfg(target_os = "linux")]
        if let Some(task) = portal_status_task {
            task.abort();
        }
        #[cfg(target_os = "linux")]
        if let Some(task) = portal_revocation_task {
            task.abort();
        }
        // Drop the display watcher early so its message-pump thread
        // unblocks before the rest of the shutdown chain runs. The
        // Drop impl posts `WM_CLOSE` and joins the thread; absent a
        // working watcher (Err path during init) this is a cheap
        // no-op.
        drop(display_watcher_handle);
        if let Some(producer) = media_producer.as_ref() {
            producer.shutdown();
        }
        if let Some(d) = clipboard_dispatcher.as_ref() {
            d.shutdown().await;
        }
        if let Some(dispatcher) = file_transfer_dispatcher.as_ref() {
            dispatcher.shutdown().await;
        }
        if let Some(dispatcher) = whiteboard_dispatcher.as_ref() {
            dispatcher.shutdown().await;
        }
        drop(file_recovery_quota);
        if !exec_registry.wait_idle(EXEC_SHUTDOWN_GRACE).await {
            warn!("Commands were still being reclaimed when the worker exited");
        }
        drop(writer_tx);
        let _ = writer_shutdown.send(());
        let _ = writer_task.await;

        info!("WorkerSession IPC loop exiting");
        Ok(())
    }
}

/// How long a stopping worker waits for its cancelled commands to report.
/// Within the daemon's three-second wait for a worker process to exit.
const EXEC_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) fn remote_access_blocks(locked: &AtomicBool, message: &ServiceToWorker) -> bool {
    locked.load(Ordering::Acquire) && !survives_remote_access_lock(message)
}

/// Preserve the dispatch identity even when the blocking storage task exits abnormally.
pub(super) async fn file_recovery_answer(
    request: desk_ipc_protocol::message::FileRecoveryRequestPayload,
    execute: impl FnOnce(
        &desk_ipc_protocol::message::FileRecoveryRequestPayload,
    ) -> desk_agent_protocol::file_recovery::FileRecoveryReply
    + Send
    + 'static,
) -> desk_ipc_protocol::message::FileRecoveryReplyPayload {
    use desk_agent_protocol::file_recovery::{
        FileRecoveryFailure, FileRecoveryOutcome, FileRecoveryReply,
    };
    let request_id = request.request_id.clone();
    let connection_id = request.connection_id.clone();
    let authority = request.authority.clone();
    let reply = tokio::task::spawn_blocking(move || execute(&request))
        .await
        .unwrap_or_else(|error| {
            log::warn!(
                "file recovery task could not finish (cancelled={})",
                error.is_cancelled()
            );
            FileRecoveryReply {
                authority,
                os_user: String::new(),
                outcome: FileRecoveryOutcome::Unavailable {
                    reason: FileRecoveryFailure::StorageUnavailable,
                },
            }
        });
    desk_ipc_protocol::message::FileRecoveryReplyPayload {
        request_id,
        connection_id,
        reply,
    }
}

/// Answer a requester-bound worker command with its typed locked-host result.
pub(super) fn reject_locked_central_request(
    writer_tx: &mpsc::UnboundedSender<WorkerToService>,
    msg: &ServiceToWorker,
    waits: &mut super::input_window_admission::ColdStartWaits,
) {
    let reply = match msg {
        ServiceToWorker::ManageFileRecovery(payload) => WorkerToService::FileRecoveryManaged(
            desk_ipc_protocol::message::FileRecoveryReplyPayload {
                request_id: payload.request_id.clone(),
                connection_id: payload.connection_id.clone(),
                reply: desk_agent_protocol::file_recovery::FileRecoveryReply {
                    authority: payload.authority.clone(),
                    os_user: String::new(),
                    outcome: desk_agent_protocol::file_recovery::FileRecoveryOutcome::Unavailable {
                        reason:
                            desk_agent_protocol::file_recovery::FileRecoveryFailure::Unauthorized,
                    },
                },
            },
        ),
        ServiceToWorker::InvokeRemoteRead(payload) => WorkerToService::RemoteReadCompleted(
            desk_ipc_protocol::message::RemoteReadCompletedPayload {
                request_id: payload.request_id.clone(),
                result: desk_ipc_protocol::message::RemoteReadResult::Error(
                    desk_agent_protocol::AgentError {
                        kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                        message: "Remote access is locked on the host".to_string(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    },
                ),
            },
        ),
        ServiceToWorker::StageComputerActionPayload(p) => {
            WorkerToService::ComputerActionPayloadStaged(
                desk_ipc_protocol::message::ComputerActionPayloadStagedIpc {
                    request_id: p.request_id.clone(),
                    connection_id: p.connection_id.clone(),
                    staged: None,
                    error_message: Some("remote access is locked".into()),
                },
            )
        }
        ServiceToWorker::ComputerActionPlan(p) => {
            waits.discard(&p.plan.execution_generation);
            WorkerToService::ComputerActionCompleted(ComputerActionCompletedPayload {
                request_id: p.request_id.clone(),
                connection_id: p.connection_id.clone(),
                completed: ComputerActionCompleted {
                    work_id: p.plan.work_id.clone(),
                    action_request_id: p.plan.action_request_id.clone(),
                    execution_generation: p.plan.execution_generation.clone(),
                    result: ComputerActionResultClass::DefinitelyNotStarted,
                    facts: vec![],
                    message: Some("remote access is locked".into()),
                    output: None,
                },
            })
        }
        ServiceToWorker::ComputerActionCancel(p) => {
            WorkerToService::ComputerActionStateReported(ComputerActionStateReportedPayload {
                request_id: p.request_id.clone(),
                connection_id: p.connection_id.clone(),
                state: ComputerActionStateReport {
                    work_id: p.cancel.work_id.clone(),
                    action_request_id: p.cancel.action_request_id.clone(),
                    execution_generation: p.cancel.execution_generation.clone(),
                    phase: ComputerActionPhase::OutcomeUnknown,
                    result: Some(ComputerActionResultClass::OutcomeUnknown),
                },
            })
        }
        ServiceToWorker::ListTerminalCommands(p) => {
            WorkerToService::SignalingError(desk_ipc_protocol::message::SignalingErrorPayload {
                request_id: p.request_id.clone(),
                connection_id: p.connection_id.clone().unwrap_or_default(),
                signaling_type:
                    desk_signal_facade::model::signal::SignalingType::TerminalCommandsListed,
                error_code: desk_utils::error::DeskErrorCode::REMOTE_ACCESS_LOCKED.code(),
                error_message: Some("remote access is locked".into()),
            })
        }
        _ => return,
    };
    let _ = writer_tx.send(reply);
}

/// Answer a command that arrived while remote access is locked as not
/// started, with the same two frames as any other refused start.
pub(super) fn reject_locked_exec(
    writer_tx: &mpsc::UnboundedSender<WorkerToService>,
    msg: ServiceToWorker,
) {
    let (request_id, connection_id, exec_request_id, audit_source_request_id) = match msg {
        ServiceToWorker::ExecPlan(payload) => (
            payload.request_id,
            payload.connection_id,
            payload.plan.exec_request_id,
            payload.audit_source_request_id,
        ),
        ServiceToWorker::ExecPtyStart(payload) => (
            payload.request_id,
            payload.connection_id,
            payload.plan.exec_request_id,
            payload.audit_source_request_id,
        ),
        _ => return,
    };
    let message = "Command was not started: remote access to this device is locked";
    let _ = writer_tx.send(WorkerToService::ExecSpawnReport(ExecSpawnReportPayload {
        request_id: request_id.clone(),
        connection_id: connection_id.clone(),
        report: desk_ipc_protocol::message::ExecSpawnReport::Failed {
            reason: message.to_string(),
        },
    }));
    let _ = writer_tx.send(WorkerToService::ExecutionCompleted(ExecResultIpcPayload {
        request_id,
        connection_id,
        result: desk_agent_protocol::exec::ExecResultPayload {
            exec_request_id,
            outcome: AgentOutcome::Err(desk_agent_protocol::AgentError {
                kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                message: message.to_string(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            }),
        },
        audit_source_request_id,
    }));
}

/// Records a dispatched controller input for echo with the connection's next
/// eligible video frame. Only inputs that carried a controller timestamp and
/// were accepted by the platform handler qualify, and only while this worker
/// streams media.
fn register_input_echo(
    producer: Option<&MediaProducer>,
    payload: &desk_ipc_protocol::message::InputPayload,
    client_time: Option<f64>,
) {
    if let (Some(producer), Some(client_time)) = (producer, client_time) {
        producer.register_input_echo(
            &payload.connection_id,
            desk_ipc_protocol::message::InputEcho {
                client_time,
                daemon_rx_us: payload.daemon_rx_us,
            },
        );
    }
}

/// Drain the inbound event transport: apply security policy on the way past,
/// forward everything else to the main loop.
///
/// Security-policy updates are applied here rather than forwarded. The main loop
/// parks on approval prompts — several gates await one inline — and a policy
/// change is often exactly what should resolve the prompt that is blocking it,
/// so routing the change through the same queue would make it wait on its own
/// effect. Applying it here keeps the mirror current no matter what the main
/// loop is doing, and it also means a policy change is not subject to the main
/// loop's locked-state filter: an operator revoking a capability while remote
/// access is locked must not have that revocation discarded.
///
/// The acknowledgement goes onto the writer queue rather than straight onto the
/// `EventSender`: that sender awaits when the bounded event transport is full,
/// and this task must never wait on the outbound direction — a stalled peer
/// would stop it draining the inbound one and strand every message behind it,
/// `Shutdown` included. Sending on the unbounded queue cannot suspend, which is
/// why nothing here is awaited except the receive itself.
pub(super) fn spawn_inbound_reader(
    mut event_rx: Box<dyn EventReceiver<ServiceToWorker>>,
    policy_mirror: Arc<PolicyMirror>,
    settings: Arc<SharedSettings>,
    ack_tx: mpsc::UnboundedSender<WorkerToService>,
    service_msg_tx: mpsc::UnboundedSender<Option<ServiceToWorker>>,
    input_monitor_window: Option<crate::worker::agent::input_monitor_control::InputWindow>,
    file_dispatcher: Option<FileTransferDispatcher>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Some(ServiceToWorker::UpdateComputerUseLocalPolicy(mut payload)) => {
                    let settings = settings.clone();
                    let ack_tx = ack_tx.clone();
                    let input_monitor_window = input_monitor_window.clone();
                    // Native calls may hold a read lease. Do not let draining
                    // those leases strand Shutdown in the inbound reader.
                    tokio::spawn(async move {
                        let mut settings = settings.write().await;
                        if payload.revision > settings.computer_use.revision {
                            settings.computer_use.revision = payload.revision;
                            settings.collection_policy.allow_screen = payload.allow_screen;
                            settings.collection_policy.allow_logs = payload.allow_logs;
                            settings.computer_use.enabled = payload.enabled;
                            settings.computer_use.browser_semantic = payload.browser_semantic;
                            settings.computer_use.communication_handoff =
                                payload.communication_handoff;
                            settings.computer_use.observe = payload.observe;
                            settings.computer_use.office_semantic = payload.office_semantic;
                            settings.computer_use.iwork_semantic = payload.iwork_semantic;
                            settings.computer_use.generic_semantic_ui = payload.generic_semantic_ui;
                            settings.computer_use.raw_input_fallback = payload.raw_input_fallback;
                            settings.computer_use.allowed_application_paths =
                                payload.allowed_application_paths.clone();
                        }
                        payload.revision = settings.computer_use.revision;
                        payload.allow_screen = settings.collection_policy.allow_screen;
                        payload.allow_logs = settings.collection_policy.allow_logs;
                        payload.enabled = settings.computer_use.enabled;
                        payload.browser_semantic = settings.computer_use.browser_semantic;
                        payload.communication_handoff = settings.computer_use.communication_handoff;
                        payload.observe = settings.computer_use.observe;
                        payload.office_semantic = settings.computer_use.office_semantic;
                        payload.iwork_semantic = settings.computer_use.iwork_semantic;
                        payload.generic_semantic_ui = settings.computer_use.generic_semantic_ui;
                        payload.raw_input_fallback = settings.computer_use.raw_input_fallback;
                        payload.allowed_application_paths =
                            settings.computer_use.allowed_application_paths.clone();
                        let monitor_wanted = settings.computer_use.input_monitor_wanted();
                        drop(settings);
                        let _ =
                            ack_tx.send(WorkerToService::ComputerUseLocalPolicyApplied(payload));
                        // After the acknowledgement: stopping the monitor can
                        // take seconds and runs on its own task.
                        if let Some(window) = input_monitor_window {
                            window.set_allowed(monitor_wanted);
                        }
                    });
                }
                Some(ServiceToWorker::UpdateSecurityPolicy(payload)) => {
                    let capability =
                        crate::model::security_approval::SecurityPermissionType::FileTransfer;
                    let before = policy_mirror.capability(capability).generation;
                    let outcome = policy_mirror.apply(payload.snapshot);
                    if before != policy_mirror.capability(capability).generation
                        && let Some(dispatcher) = file_dispatcher.clone()
                    {
                        tokio::spawn(async move { dispatcher.refresh_preview_policy().await });
                    }
                    // An error means the writer queue is gone, i.e. the session
                    // is tearing down and nobody is waiting for the
                    // acknowledgement any more.
                    let _ = ack_tx.send(WorkerToService::SecurityPolicyApplied(
                        SecurityPolicyAppliedPayload {
                            operation_id: payload.operation_id,
                            outcome,
                        },
                    ));
                }
                Some(msg) => {
                    if service_msg_tx.send(Some(msg)).is_err() {
                        break;
                    }
                }
                None => {
                    let _ = service_msg_tx.send(None);
                    break;
                }
            }
        }
    })
}
