//! Telling a worker's messages apart from its replacement's.
//!
//! Replacing a worker does not silence it. Whatever it had already put on the
//! wire, and whatever its bridge had already queued, arrives after the
//! replacement is installed — so the daemon has to be able to look at a message
//! and say which worker it came from. These cover that decision; the handlers
//! downstream all assume it has already been made.
//!
//! Platform-independent by design: all three host forms (portable, desk-server,
//! service-daemon) run the same daemon-worker link, differing only in whether
//! the bridge spans processes.

use super::*;

fn test_manager() -> (WorkerManager, WorkerMessageReceiver) {
    let settings = web::Data::from(Arc::new(crate::model::settings::SharedSettings::from(
        crate::model::settings::Settings::default(),
    )));
    WorkerManager::new(settings, PcRegistry::new())
}

/// Installs a worker and returns its incarnation. The command receiver is
/// dropped: these tests never look at what the daemon sends downwards.
async fn install_worker(manager: &WorkerManager) -> WorkerIncarnation {
    let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel::<ServiceToWorker>();
    manager.install_active_for_test(ipc_tx).await
}

fn resident_key(name: &str) -> WorkerKey {
    WorkerKey {
        session: desk_ipc_protocol::message::SessionKey {
            platform_session_id: name.to_string(),
            session_generation: 1,
        },
        desktop: DesktopTarget::LinuxSession,
    }
}

fn ready_media_capabilities() -> MediaCapabilities {
    use desk_signal_facade::model::image_capture::{DisplayInfo, DisplayRect};

    MediaCapabilities {
        video_codecs: vec![desk_ipc_protocol::message::MediaCodec::H264],
        video_device_list: std::collections::BTreeMap::from([(
            "portal".to_string(),
            vec![DisplayInfo {
                device_name: "portal-display".to_string(),
                display_device_name: None,
                desktop_coordinates: DisplayRect {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                resolutions: vec![],
                attached_to_desktop: true,
                rotation: 0,
                current_capture_resolution: None,
            }],
        )]),
        ..MediaCapabilities::default()
    }
}

async fn install_resident(manager: &WorkerManager, key: WorkerKey) -> WorkerIncarnation {
    let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel::<ServiceToWorker>();
    manager.install_resident_for_test(key, ipc_tx).await
}

/// The ordinary case: the worker that is running is heard.
#[tokio::test]
async fn the_running_worker_is_heard() {
    let (manager, _worker_rx) = test_manager();
    let worker = install_worker(&manager).await;

    assert!(manager.note_message_from(None, worker).await);
}

/// A worker that has been replaced is not. Its message describes a process the
/// daemon has already torn down — acting on it means letting a worker that is
/// gone overwrite what the daemon believes about the one that took its place.
#[tokio::test]
async fn a_replaced_worker_is_not() {
    let (manager, _worker_rx) = test_manager();
    let outgoing = install_worker(&manager).await;
    let incoming = install_worker(&manager).await;

    assert_ne!(
        outgoing, incoming,
        "a replacement must be a different worker, not the same slot reused",
    );
    assert!(!manager.note_message_from(None, outgoing).await);
    assert!(manager.note_message_from(None, incoming).await);
}

#[tokio::test]
async fn resident_sessions_have_independent_incarnation_fences() {
    let (manager, _worker_rx) = test_manager();
    let first_key = resident_key("session-a");
    let second_key = resident_key("session-b");
    let first = install_resident(&manager, first_key.clone()).await;
    let second = install_resident(&manager, second_key.clone()).await;

    assert!(manager.note_message_from(Some(&first_key), first).await);
    assert!(manager.note_message_from(Some(&second_key), second).await);
    assert!(!manager.note_message_from(Some(&first_key), second).await);
    assert!(!manager.note_message_from(Some(&second_key), first).await);
}

#[tokio::test]
async fn replacing_one_resident_does_not_supersede_another_session() {
    let (manager, _worker_rx) = test_manager();
    let first_key = resident_key("session-a");
    let second_key = resident_key("session-b");
    let old_first = install_resident(&manager, first_key.clone()).await;
    let second = install_resident(&manager, second_key.clone()).await;
    let new_first = install_resident(&manager, first_key.clone()).await;

    assert!(!manager.note_message_from(Some(&first_key), old_first).await);
    assert!(manager.note_message_from(Some(&first_key), new_first).await);
    assert!(manager.note_message_from(Some(&second_key), second).await);
}

#[test]
fn resident_lane_gates_are_replaced_per_key_not_globally() {
    let (manager, _worker_rx) = test_manager();
    let first_key = resident_key("session-a");
    let second_key = resident_key("session-b");
    let old_first = manager.mint_resident_worker(first_key.clone());
    let second = manager.mint_resident_worker(second_key);
    let old_first_gate = old_first.gate();
    let second_gate = second.gate();

    let new_first = manager.mint_resident_worker(first_key);

    assert!(!old_first_gate.is_current());
    assert!(new_first.gate().is_current());
    assert!(second_gate.is_current());
}

#[tokio::test]
async fn connection_target_dispatch_reaches_only_the_selected_resident() {
    let (manager, _worker_rx) = test_manager();
    manager.enable_session_targeting_for_test();
    let first_key = resident_key("session-a");
    let second_key = resident_key("session-b");
    let (first_tx, mut first_rx) = mpsc::unbounded_channel();
    let (second_tx, mut second_rx) = mpsc::unbounded_channel();
    manager
        .install_resident_for_test(first_key.clone(), first_tx)
        .await;
    manager
        .install_resident_for_test(second_key, second_tx)
        .await;
    manager
        .bind_connection_target("connection-a", &first_key.session)
        .unwrap();

    manager
        .send_to_connection_worker("connection-a", ServiceToWorker::RefreshCapabilities)
        .await
        .unwrap();

    assert!(matches!(
        first_rx.recv().await,
        Some(ServiceToWorker::RefreshCapabilities)
    ));
    assert!(second_rx.try_recv().is_err());
    assert!(
        manager
            .send_to_connection_worker("unbound", ServiceToWorker::RefreshCapabilities,)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn interactive_route_switches_per_desktop_but_session_resources_stay_on_default() {
    let (manager, _worker_rx) = test_manager();
    manager.enable_session_targeting_for_test();
    let session = desk_ipc_protocol::message::SessionKey {
        platform_session_id: "7".to_string(),
        session_generation: 3,
    };
    let default_key = WorkerKey {
        session: session.clone(),
        desktop: DesktopTarget::WindowsDefault,
    };
    let winlogon_key = WorkerKey {
        session: session.clone(),
        desktop: DesktopTarget::WindowsWinlogon,
    };
    let (default_tx, mut default_rx) = mpsc::unbounded_channel();
    let (winlogon_tx, mut winlogon_rx) = mpsc::unbounded_channel();
    let default_incarnation = manager
        .install_resident_for_test(default_key.clone(), default_tx)
        .await;
    let winlogon_incarnation = manager
        .install_resident_for_test(winlogon_key.clone(), winlogon_tx)
        .await;
    manager
        .bind_connection_target("connection-7", &session)
        .unwrap();
    manager.active_interactive_routes.lock().unwrap().insert(
        session.clone(),
        ActiveInteractiveRoute {
            worker_key: default_key.clone(),
            incarnation: default_incarnation,
            route_epoch: 1,
            activated_at: Instant::now(),
            activated_at_unix_ms: 100,
            accepting_interactive: true,
        },
    );
    manager
        .send_to_interactive_connection_worker(
            "connection-7",
            ServiceToWorker::MouseInput(desk_ipc_protocol::message::InputPayload {
                daemon_rx_us: 0,
                connection_id: "connection-7".to_string(),
                data: vec![1],
            }),
        )
        .await
        .unwrap();
    assert!(matches!(
        default_rx.recv().await,
        Some(ServiceToWorker::MouseInput(_))
    ));

    manager
        .active_interactive_routes
        .lock()
        .unwrap()
        .get_mut(&session)
        .unwrap()
        .accepting_interactive = false;
    assert!(
        manager
            .send_to_interactive_connection_worker(
                "connection-7",
                ServiceToWorker::MouseInput(desk_ipc_protocol::message::InputPayload {
                    daemon_rx_us: 0,
                    connection_id: "connection-7".to_string(),
                    data: vec![9],
                }),
            )
            .await
            .is_err(),
        "human input must be dropped while the desktop route is transitioning"
    );

    manager.active_interactive_routes.lock().unwrap().insert(
        session.clone(),
        ActiveInteractiveRoute {
            worker_key: winlogon_key,
            incarnation: winlogon_incarnation,
            route_epoch: 2,
            activated_at: Instant::now(),
            activated_at_unix_ms: 200,
            accepting_interactive: true,
        },
    );
    manager
        .send_to_interactive_connection_worker(
            "connection-7",
            ServiceToWorker::KeyboardInput(desk_ipc_protocol::message::InputPayload {
                daemon_rx_us: 0,
                connection_id: "connection-7".to_string(),
                data: vec![2],
            }),
        )
        .await
        .unwrap();
    assert!(matches!(
        winlogon_rx.recv().await,
        Some(ServiceToWorker::KeyboardInput(_))
    ));

    manager
        .send_to_connection_worker("connection-7", ServiceToWorker::RefreshCapabilities)
        .await
        .unwrap();
    assert!(matches!(
        default_rx.recv().await,
        Some(ServiceToWorker::RefreshCapabilities)
    ));
    assert!(winlogon_rx.try_recv().is_err());
}

#[tokio::test]
async fn interactive_route_waits_for_the_exact_worker_epoch_ack() {
    let (manager, _worker_rx) = test_manager();
    let key = resident_key("session-ack");
    let (command_tx, mut command_rx) = mpsc::unbounded_channel();
    let incarnation = manager
        .install_resident_for_test(key.clone(), command_tx)
        .await;
    let applying = {
        let manager = manager.clone();
        let key = key.clone();
        tokio::spawn(async move {
            manager
                .request_interactive_route_state(&key, incarnation, 7, true)
                .await
        })
    };

    assert!(matches!(
        command_rx.recv().await,
        Some(ServiceToWorker::SetInteractiveRoute(
            InteractiveRouteCommandPayload {
                route_epoch: 7,
                active: true,
            }
        ))
    ));
    assert!(
        !manager.complete_interactive_route_ack(
            &key,
            WorkerIncarnation(incarnation.0.saturating_add(1)),
            InteractiveRouteAppliedPayload {
                route_epoch: 7,
                active: true,
                applied_at_unix_ms: 10,
            },
        ),
        "another incarnation must not satisfy the pending activation"
    );
    assert!(!applying.is_finished());
    assert!(manager.complete_interactive_route_ack(
        &key,
        incarnation,
        InteractiveRouteAppliedPayload {
            route_epoch: 7,
            active: true,
            applied_at_unix_ms: 11,
        },
    ));
    let applied = applying.await.unwrap().unwrap();
    assert_eq!(applied.route_epoch, 7);
    assert!(applied.active);

    assert_eq!(manager.allocate_interactive_route_epoch(&key.session), 1);
    assert_eq!(manager.allocate_interactive_route_epoch(&key.session), 2);
}

#[tokio::test]
async fn remote_desktop_readiness_waits_for_interactive_activation_ack() {
    use crate::daemon::session_target::{
        SessionCandidate, SessionCapability, SessionTargetSelectionError,
    };

    let (manager, _worker_rx) = test_manager();
    let key = resident_key("session-readiness");
    manager.session_targets.upsert(SessionCandidate {
        session: key.session.clone(),
        display_name: "Session readiness".to_string(),
        session_type: Some("wayland".to_string()),
        seat: Some("seat0".to_string()),
        foreground: true,
        remote_desktop_ready: false,
        terminal_ready: false,
        file_ready: false,
        agent_ready: false,
    });
    let (command_tx, mut command_rx) = mpsc::unbounded_channel();
    let incarnation = manager
        .install_resident_for_test(key.clone(), command_tx)
        .await;
    let caps = ready_media_capabilities();

    assert!(
        manager
            .set_resident_worker_capabilities(&key, caps.clone())
            .await
    );
    assert!(manager.set_resident_worker_capabilities(&key, caps).await);
    assert_eq!(
        manager
            .session_targets
            .select(SessionCapability::RemoteDesktop, None),
        Err(SessionTargetSelectionError::Unavailable),
        "capabilities alone must not admit a desktop connection"
    );
    assert_eq!(
        manager
            .session_targets
            .list_for(SessionCapability::Terminal)
            .1
            .len(),
        1,
        "non-interactive session operations become ready independently"
    );

    let ServiceToWorker::SetInteractiveRoute(command) = command_rx.recv().await.unwrap() else {
        panic!("expected interactive activation command");
    };
    assert!(command.active);
    assert!(manager.complete_interactive_route_ack(
        &key,
        incarnation,
        InteractiveRouteAppliedPayload {
            route_epoch: command.route_epoch,
            active: true,
            applied_at_unix_ms: 20,
        },
    ));

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if manager
                .session_targets
                .select(SessionCapability::RemoteDesktop, None)
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("activation acknowledgement must publish desktop readiness");
    assert!(
        tokio::time::timeout(Duration::from_millis(25), command_rx.recv())
            .await
            .is_err(),
        "duplicate capability reports must not re-activate an already current route"
    );
}

#[tokio::test]
async fn linux_sessions_publish_independent_active_routes_and_require_selection() {
    use crate::daemon::session_target::{
        SessionCandidate, SessionCapability, SessionTargetSelectionError,
    };

    let (manager, _worker_rx) = test_manager();
    manager.enable_session_targeting_for_test();
    let first_key = resident_key("linux-session-a");
    let second_key = resident_key("linux-session-b");
    for (index, key) in [&first_key, &second_key].into_iter().enumerate() {
        manager.session_targets.upsert(SessionCandidate {
            session: key.session.clone(),
            display_name: format!("Linux session {}", index + 1),
            session_type: Some("wayland".to_string()),
            seat: Some(format!("seat{index}")),
            foreground: index == 0,
            remote_desktop_ready: false,
            terminal_ready: false,
            file_ready: false,
            agent_ready: false,
        });
    }
    let (first_tx, mut first_rx) = mpsc::unbounded_channel();
    let (second_tx, mut second_rx) = mpsc::unbounded_channel();
    let first_incarnation = manager
        .install_resident_for_test(first_key.clone(), first_tx)
        .await;
    let second_incarnation = manager
        .install_resident_for_test(second_key.clone(), second_tx)
        .await;

    assert!(
        manager
            .set_resident_worker_capabilities(&first_key, ready_media_capabilities())
            .await
    );
    assert!(
        manager
            .set_resident_worker_capabilities(&second_key, ready_media_capabilities())
            .await
    );
    let ServiceToWorker::SetInteractiveRoute(first_command) = first_rx.recv().await.unwrap() else {
        panic!("first Linux session must receive activation");
    };
    let ServiceToWorker::SetInteractiveRoute(second_command) = second_rx.recv().await.unwrap()
    else {
        panic!("second Linux session must receive activation");
    };
    assert!(manager.complete_interactive_route_ack(
        &first_key,
        first_incarnation,
        InteractiveRouteAppliedPayload {
            route_epoch: first_command.route_epoch,
            active: true,
            applied_at_unix_ms: 30,
        },
    ));
    assert!(manager.complete_interactive_route_ack(
        &second_key,
        second_incarnation,
        InteractiveRouteAppliedPayload {
            route_epoch: second_command.route_epoch,
            active: true,
            applied_at_unix_ms: 31,
        },
    ));

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if manager
                .session_targets
                .list_for(SessionCapability::RemoteDesktop)
                .1
                .len()
                == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both Linux sessions must become independently interactive");
    assert!(manager.resident_worker_is_active_interactive(&first_key, first_incarnation));
    assert!(manager.resident_worker_is_active_interactive(&second_key, second_incarnation));
    assert_eq!(
        manager.resolve_session_target(SessionCapability::RemoteDesktop, None),
        Err(SessionTargetSelectionError::SelectionRequired),
        "multiple active desktops must never be resolved by foreground or order"
    );
}

#[tokio::test]
async fn process_wide_remote_access_state_reaches_and_waits_for_every_resident() {
    let (manager, _worker_rx) = test_manager();
    manager.enable_session_targeting_for_test();
    let (first_tx, mut first_rx) = mpsc::unbounded_channel();
    let (second_tx, mut second_rx) = mpsc::unbounded_channel();
    manager
        .install_resident_for_test(resident_key("session-a"), first_tx)
        .await;
    manager
        .install_resident_for_test(resident_key("session-b"), second_tx)
        .await;

    let applying = {
        let manager = manager.clone();
        tokio::spawn(async move {
            manager
                .apply_remote_access_state(
                    desk_ipc_protocol::message::RemoteAccessStatePayload {
                        operation_id: "lock-7".to_string(),
                        state_version: 7,
                        locked: true,
                    },
                    Duration::from_secs(1),
                )
                .await
        })
    };

    for receiver in [&mut first_rx, &mut second_rx] {
        let ServiceToWorker::SetRemoteAccessState(payload) = receiver.recv().await.unwrap() else {
            panic!("expected remote-access broadcast");
        };
        manager.complete_remote_access_ack(
            desk_ipc_protocol::message::RemoteAccessStateAppliedPayload {
                operation_id: payload.operation_id,
                state_version: payload.state_version,
                cancelled_terminals: 0,
                cancelled_transfers: 0,
                cancelled_execs: 0,
            },
        );
    }

    assert_eq!(applying.await.unwrap(), Ok(true));
}

#[test]
fn resident_output_gate_requires_matching_connection_binding() {
    let (manager, _worker_rx) = test_manager();
    let first_key = resident_key("session-a");
    let second_key = resident_key("session-b");
    let first = manager.mint_resident_worker(first_key.clone());
    manager
        .bind_connection_target("connection-a", &first_key.session)
        .unwrap();

    assert!(first.gate().owns_session_connection("connection-a"));
    assert!(!first.gate().owns_session_connection("missing"));
    let second = manager.mint_resident_worker(second_key);
    assert!(!second.gate().owns_session_connection("connection-a"));
}

#[test]
fn session_logout_can_enumerate_only_its_bound_connections() {
    let (manager, _worker_rx) = test_manager();
    let first = resident_key("session-a");
    let second = resident_key("session-b");
    manager
        .bind_connection_target("connection-a1", &first.session)
        .unwrap();
    manager
        .bind_connection_target("connection-a2", &first.session)
        .unwrap();
    manager
        .bind_connection_target("connection-b", &second.session)
        .unwrap();

    let mut ids = manager.connection_ids_for_session(&first.session);
    ids.sort();
    assert_eq!(ids, ["connection-a1", "connection-a2"]);
}

/// Portal authorization is owned by the user-session worker. Replacing that
/// worker must invalidate both ready and in-flight snapshots; otherwise the
/// daemon could keep reporting Pending forever or admit against a dead session.
#[tokio::test]
async fn a_replacement_clears_the_previous_workers_portal_snapshot() {
    let (manager, _worker_rx) = test_manager();
    install_worker(&manager).await;
    manager.set_wayland_portal_snapshot(desk_wayland_portal::PortalSnapshot {
        phase: desk_wayland_portal::PortalPhase::Preparing,
        capabilities: desk_wayland_portal::PortalCapabilities::default(),
        availability: desk_wayland_portal::PortalAvailability::default(),
        target: Some(desk_wayland_portal::AuthorizationTarget::ScreenAndInput),
        operation_id: Some("op-7".to_string()),
        generation: 3,
        restore_token_persisted: false,
        requires_local_action: true,
        reason_code: None,
        reason: None,
    });
    assert!(manager.wayland_portal_snapshot().is_some());
    #[cfg(target_os = "linux")]
    assert_eq!(
        manager.linux_display_server(),
        desk_utils::linux_display::LinuxDisplayServer::Wayland
    );

    install_worker(&manager).await;

    assert!(
        manager.wayland_portal_snapshot().is_none(),
        "a replacement starts NotConfigured until it publishes its own snapshot",
    );
}

/// Every message counts as a sign of life, but only for the worker that sent
/// it. A replaced worker's backlog arriving must not stand in for a replacement
/// that has never spoken — that is exactly the case the watchdog exists to
/// catch, and crediting the backlog would keep it quiet through the whole
/// timeout.
#[tokio::test]
async fn a_replaced_workers_backlog_is_not_its_successors_heartbeat() {
    let (manager, _worker_rx) = test_manager();
    let outgoing = install_worker(&manager).await;
    let incoming = install_worker(&manager).await;

    let installed_at = manager
        .active_worker_snapshot()
        .await
        .expect("a worker is installed")
        .3;

    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(!manager.note_message_from(None, outgoing).await);
    assert_eq!(
        manager
            .active_worker_snapshot()
            .await
            .expect("a worker is installed")
            .3,
        installed_at,
        "the replacement has said nothing, so its last sign of life must not move",
    );

    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(manager.note_message_from(None, incoming).await);
    assert!(
        manager
            .active_worker_snapshot()
            .await
            .expect("a worker is installed")
            .3
            > installed_at,
        "the replacement speaking for itself is what counts",
    );
}

#[tokio::test]
async fn bounded_resident_pool_churn_reclaims_workers_targets_and_bindings() {
    let (manager, _worker_rx) = test_manager();
    manager.enable_session_targeting_for_test();
    let mut keys = Vec::new();
    let mut command_receivers = Vec::new();

    for index in 0..MAX_RESIDENT_SESSION_WORKERS {
        let key = resident_key(&format!("bounded-session-{index}"));
        manager
            .session_targets()
            .upsert(crate::daemon::session_target::SessionCandidate {
                session: key.session.clone(),
                display_name: format!("Desktop {index}"),
                session_type: Some("wayland".to_string()),
                seat: Some(format!("seat{index}")),
                foreground: index == 0,
                remote_desktop_ready: true,
                terminal_ready: true,
                file_ready: true,
                agent_ready: true,
            });
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        manager
            .install_resident_for_test(key.clone(), command_tx)
            .await;
        manager
            .bind_connection_target(&format!("connection-{index}"), &key.session)
            .unwrap();
        keys.push(key);
        command_receivers.push(command_rx);
    }

    assert_eq!(
        manager.resident_worker_snapshots().await.len(),
        MAX_RESIDENT_SESSION_WORKERS
    );
    assert_eq!(
        manager
            .session_targets()
            .list_for(crate::daemon::session_target::SessionCapability::Agent)
            .1
            .len(),
        MAX_RESIDENT_SESSION_WORKERS
    );

    for (index, key) in keys.iter().enumerate() {
        manager.clear_connection_target(&format!("connection-{index}"));
        assert!(manager.session_targets().remove(&key.session));
        manager.stop_resident_worker(key).await;
    }

    assert!(manager.resident_worker_snapshots().await.is_empty());
    assert!(
        manager
            .session_targets()
            .list_for(crate::daemon::session_target::SessionCapability::Agent)
            .1
            .is_empty()
    );
    for (index, receiver) in command_receivers.iter_mut().enumerate().take(keys.len()) {
        assert!(
            manager
                .connection_target(&format!("connection-{index}"))
                .is_none()
        );
        assert!(matches!(receiver.try_recv(), Ok(ServiceToWorker::Shutdown)));
    }
}

/// A pipe server waits up to fifteen seconds for its worker to dial in, and a
/// desktop switch inside that window installs a replacement. When the wait then
/// fails, restarting on the abandoned worker's behalf would kill the one that
/// is actually running.
#[tokio::test]
async fn a_replaced_worker_does_not_get_to_order_a_restart() {
    let (manager, _worker_rx) = test_manager();
    let abandoned = install_worker(&manager).await;
    let running = install_worker(&manager).await;

    assert!(!manager.restart_is_still_wanted(abandoned).await);
    assert!(manager.restart_is_still_wanted(running).await);
}

/// A start that failed before installing anything leaves no worker to compare
/// against. The pipe server reporting the failure afterwards is the only thing
/// that will bring a worker back, so it has to be believed.
#[tokio::test]
async fn a_failed_start_stays_recoverable() {
    let (manager, _worker_rx) = test_manager();
    let never_installed = manager.mint_worker().incarnation();

    assert!(manager.restart_is_still_wanted(never_installed).await);
}

/// Incarnations are minted, never recycled. A reused number would make a late
/// message from a long-dead worker indistinguishable from a live one.
#[tokio::test]
async fn incarnations_are_never_reused() {
    let (manager, _worker_rx) = test_manager();

    let minted: Vec<_> = (0..8)
        .map(|_| manager.mint_worker().incarnation())
        .collect();
    let distinct: std::collections::HashSet<_> = minted.iter().copied().collect();

    assert_eq!(distinct.len(), minted.len());
}

/// The sink is what makes the whole scheme work: a bridge serves one worker, so
/// it stamps what it forwards without the worker having to know its own name.
#[tokio::test]
async fn a_sink_stamps_what_it_forwards() {
    let (manager, mut worker_rx) = test_manager();
    let first = manager.mint_worker();
    let second = manager.mint_worker();

    assert_ne!(
        first.incarnation(),
        second.incarnation(),
        "two workers sharing one name would leave the stamp saying nothing",
    );
    assert!(first.send(WorkerToService::Ready));
    assert!(second.send(WorkerToService::Ready));

    assert_eq!(
        worker_rx.recv().await.expect("first message").incarnation,
        first.incarnation(),
    );
    assert_eq!(
        worker_rx.recv().await.expect("second message").incarnation,
        second.incarnation(),
    );
}

/// A worker's other two lanes carry no messages to stamp — a video frame says
/// nothing about which worker captured it — so they ask the same question a
/// different way.
mod lanes {
    use super::*;
    use crate::model::settings::{Settings, SharedSettings, StartupMode};
    use desk_ipc_protocol::message::{MediaCodec, MediaFrame, MediaFrameKind};
    use desk_signal_facade::model::signal::{RemoteSessionPurpose, RequestRemoteModel};

    /// A manager sharing a registry with the caller, so a test can watch what
    /// the drains do to it.
    fn manager_over(registry: PcRegistry) -> (WorkerManager, WorkerMessageReceiver) {
        let mut settings = Settings::default();
        settings.args.startup_mode = StartupMode::ServiceDaemon;
        let settings = web::Data::from(Arc::new(SharedSettings::from(settings)));
        WorkerManager::new(settings, registry)
    }

    async fn paused_connection(registry: &PcRegistry, connection_id: &str) {
        let request_remote = RequestRemoteModel {
            session_target_id: None,
            requested_wayland_control_mode: Some("auto".to_string()),
            purpose: RemoteSessionPurpose::RemoteDesktop,
            ice_servers: vec![],
            grant_session_id: None,
            org_id: None,
        };
        let mut settings = Settings::default();
        settings.args.startup_mode = StartupMode::ServiceDaemon;
        let pc = registry
            .create_for_request_remote(connection_id, &request_remote, &settings)
            .await
            .expect("create");
        {
            let pc = pc.read().await;
            let mut fence = pc.media_output_fence.write().await;
            fence.video_epoch = "test-epoch".to_string();
            fence.video_generation = 1;
        }
        registry.pause_all_media().await;
    }

    fn key_frame(connection_id: &str) -> MediaFrame {
        MediaFrame {
            input_echo: None,
            connection_id: connection_id.into(),
            connection_epoch: "test-epoch".to_string(),
            generation: 1,
            seq: 0,
            ts_ns: 0,
            duration_ns: 16_666_666,
            kind: MediaFrameKind::VideoI,
            codec: MediaCodec::H264,
            payload: vec![0x22; 32],
        }
    }

    async fn is_paused(registry: &PcRegistry, connection_id: &str) -> bool {
        registry
            .get(connection_id)
            .await
            .expect("the connection is registered")
            .read()
            .await
            .media_paused
            .load(Ordering::Relaxed)
    }

    /// The control: a key frame from the worker that is running is exactly what
    /// a paused connection is waiting for, and it must still get through.
    #[tokio::test]
    async fn a_key_frame_from_the_running_worker_resumes_a_paused_connection() {
        let registry = PcRegistry::new();
        let (manager, _worker_rx) = manager_over(registry.clone());
        paused_connection(&registry, "conn-live").await;
        let worker = manager.mint_worker();
        let (media_tx, media_rx) = inprocess::make_media();
        let drain = spawn_media_receiver_task(media_rx, registry.clone(), worker.gate());

        media_tx.send_frame(key_frame("conn-live")).await.unwrap();
        drop(media_tx);
        drain.await.expect("the drain ran to the end of the lane");

        assert!(!is_paused(&registry, "conn-live").await);
    }

    /// And the case that matters: the same frame from a worker that has been
    /// replaced. Nothing on it says so — it is the first key frame the paused
    /// connection has seen, so it would be taken as the replacement's, and the
    /// browser would be shown the desktop the daemon just moved away from.
    #[tokio::test]
    async fn a_key_frame_from_a_replaced_worker_leaves_the_connection_paused() {
        let registry = PcRegistry::new();
        let (manager, _worker_rx) = manager_over(registry.clone());
        paused_connection(&registry, "conn-swapped").await;
        let outgoing = manager.mint_worker();
        let (media_tx, media_rx) = inprocess::make_media();
        let drain = spawn_media_receiver_task(media_rx, registry.clone(), outgoing.gate());

        // A replacement is started. The outgoing worker's lane is still open and
        // still has this frame in it.
        let _incoming = manager.mint_worker();
        media_tx
            .send_frame(key_frame("conn-swapped"))
            .await
            .unwrap();
        drop(media_tx);
        drain.await.expect("the drain ran to the end of the lane");

        assert!(
            is_paused(&registry, "conn-swapped").await,
            "only the worker running now may tell a connection the swap is over",
        );
    }

    /// Taking a worker away with nothing to replace it closes its lanes too. A
    /// shutting-down daemon has no more use for what a worker had queued than a
    /// replaced one does.
    #[tokio::test]
    async fn retiring_the_last_worker_closes_its_lanes() {
        let registry = PcRegistry::new();
        let (manager, _worker_rx) = manager_over(registry.clone());
        let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel::<ServiceToWorker>();
        manager.install_active_for_test(ipc_tx).await;
        let gate = manager.mint_worker().gate();
        assert!(gate.is_current(), "a freshly named worker owns its lanes");

        manager.shutdown_all().await;

        assert!(!gate.is_current());
    }
}

/// Stopping a resident worker announces that instance so its central
/// executions can be settled; shutting the daemon down announces nothing,
/// because the next start settles what a stopped daemon left behind.
#[tokio::test]
async fn stopping_a_resident_worker_announces_it_but_shutdown_does_not() {
    let (manager, _worker_rx) = test_manager();
    let mut retired = manager.take_retired_worker_receiver().unwrap();
    assert!(manager.take_retired_worker_receiver().is_none());
    let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
    let stopped = resident_key("session-1");
    let incarnation = manager
        .install_resident_for_test(stopped.clone(), ipc_tx.clone())
        .await;
    manager
        .install_resident_for_test(resident_key("session-2"), ipc_tx.clone())
        .await;
    manager.install_active_for_test(ipc_tx).await;

    manager.stop_resident_worker(&stopped).await;
    assert_eq!(
        retired.try_recv().unwrap(),
        RetiredWorker {
            worker_key: Some(stopped),
            incarnation,
        }
    );

    manager.shutdown_all().await;
    assert!(retired.try_recv().is_err());
}

/// The remote-access recycle takes the in-process worker out of service on
/// its own path and announces it before any replacement is attempted.
#[tokio::test]
async fn recycling_the_in_process_worker_announces_it() {
    let (manager, _worker_rx) = test_manager();
    let mut retired = manager.take_retired_worker_receiver().unwrap();
    let (ipc_tx, _ipc_rx) = mpsc::unbounded_channel();
    let incarnation = manager.install_active_for_test(ipc_tx).await;
    {
        let mut inner = manager.inner.lock().await;
        let worker = inner.active_worker.as_mut().unwrap();
        worker.inprocess_task = Some(tokio::spawn(async {}));
        worker.inprocess_restart = Some(InprocessRestart {
            args: Args::default(),
            host_control_hub: Arc::new(HostControlHub::new_local()),
            computer_use_broker: Arc::new(
                crate::worker::agent::computer_use_broker::ComputerUseBroker::new(),
            ),
        });
    }
    // Refuses the replacement start, so the test runs no real worker.
    manager
        .media_worker_restart_required
        .store(true, Ordering::Release);

    assert!(manager.recycle_for_remote_access_timeout().await.is_err());
    assert_eq!(
        retired.try_recv().unwrap(),
        RetiredWorker {
            worker_key: None,
            incarnation,
        }
    );
    assert!(retired.try_recv().is_err());
}

#[tokio::test]
async fn inprocess_return_and_panic_report_the_exact_worker() {
    for panics in [false, true] {
        let (manager, _) = test_manager();
        let mut notices = manager.take_retired_worker_receiver().unwrap();
        let incarnation = install_worker(&manager).await;
        let exit = InprocessExit {
            manager: manager.clone(),
            incarnation,
        };
        let worker = tokio::spawn(exit.observe(async move {
            assert!(!panics, "simulated worker panic");
        }));
        assert_eq!(worker.await.is_err(), panics);
        assert_eq!(
            notices.try_recv().unwrap(),
            RetiredWorker {
                worker_key: None,
                incarnation
            }
        );
        assert!(notices.try_recv().is_err());
    }
}
