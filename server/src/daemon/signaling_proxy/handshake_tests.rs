//! Exercise the host connection loop against a loopback WebSocket server.

use super::*;
use actix_web::{App, HttpRequest, HttpResponse, HttpServer};
use tokio::sync::{Notify, mpsc};

#[derive(Default)]
struct Upgrade {
    arrived: Notify,
    release: Notify,
}

#[actix_web::test]
async fn each_host_link_answers_its_own_socket_and_queues_manager_support_during_upgrade() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let upgrade = web::Data::new(Upgrade::default());
    let (observed, mut frames) = mpsc::unbounded_channel::<SignalingModel>();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = HttpServer::new({
        let upgrade = upgrade.clone();
        move || {
            App::new()
                .app_data(upgrade.clone())
                .app_data(web::Data::new(observed.clone()))
                .route("/signaling", web::get().to(paused_upgrade))
        }
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let control = server.handle();
    actix_web::rt::spawn(server);

    for (mode, lane) in [
        (StartupMode::Default, RemoteAccessCentralLink::Local),
        (
            StartupMode::DeskServer,
            RemoteAccessCentralLink::RemoteSignal,
        ),
        (StartupMode::ServiceDaemon, RemoteAccessCentralLink::Local),
        (StartupMode::ServiceDaemon, RemoteAccessCentralLink::Manager),
    ] {
        let (ctx, mut unrelated) = tests::make_router_ctx().await;
        {
            let mut settings = ctx.settings.write().await;
            settings.system.get_or_generate_client_id();
            settings.args.startup_mode = mode;
        }
        let manager = lane == RemoteAccessCentralLink::Manager;
        let proxy = {
            let ctx = ctx.clone();
            actix_web::rt::spawn(async move {
                maintain_proxy_connection(
                    ctx.settings.clone(),
                    &ctx,
                    format!("ws://{address}/signaling"),
                    "test-credential".into(),
                    LinkStateHandle::None,
                    None,
                    lane,
                    &Default::default(),
                    Arc::default(),
                )
                .await
                .is_ok()
            })
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            upgrade.arrived.notified().await;
            let support =
                SignalingModel::new_request(SignalingType::RequestSupportCode, None, None::<&()>)
                    .unwrap();
            ctx.upstreams
                .to_manager(serde_json::to_string(&support).unwrap());
            upgrade.release.notify_one();
            let mut rejection_seen = false;
            let mut support_seen = false;
            while !rejection_seen || (manager && !support_seen) {
                let delivered = frames.recv().await.unwrap();
                match delivered.signaling_type {
                    SignalingType::RequestSupportCode => {
                        assert!(manager);
                        assert_eq!(delivered.request_id, support.request_id);
                        assert!(!support_seen);
                        support_seen = true;
                    }
                    SignalingType::EdgeExecutionCompleted => {
                        assert_eq!(delivered.request_id, "loopback-request");
                        assert!(!rejection_seen);
                        rejection_seen = true;
                    }
                    _ => {}
                }
            }
            assert!(unrelated.try_recv().is_err());
        })
        .await
        .expect("the host failed to answer on its WebSocket");
        proxy.abort();
        let _ = proxy.await;
    }
    control.stop(false).await;
}

async fn paused_upgrade(
    req: HttpRequest,
    body: web::Payload,
    gate: web::Data<Upgrade>,
    observed: web::Data<mpsc::UnboundedSender<SignalingModel>>,
) -> actix_web::Result<HttpResponse> {
    gate.arrived.notify_one();
    gate.release.notified().await;
    let (response, mut session, mut stream) = actix_ws::handle(&req, body)?;
    actix_web::rt::spawn(async move {
        let request = SignalingModel::new(
            "loopback-request",
            SignalingType::ExecuteEdgePlan,
            None,
            None,
            None,
            None,
        );
        session
            .text(serde_json::to_string(&request).unwrap())
            .await
            .unwrap();
        while let Some(Ok(frame)) = stream.next().await {
            if let actix_ws::Message::Text(text) = frame
                && let Ok(model) = serde_json::from_str(&text)
            {
                let _ = observed.send(model);
            }
        }
        let _ = session.close(None).await;
    });
    Ok(response)
}

async fn seed_settings_for_proxy(ctx: &RouterContext) {
    let mut settings = ctx.settings.write().await;
    settings.system.get_or_generate_client_id();
    settings.args.startup_mode = StartupMode::DeskServer;
}

#[actix_web::test]
async fn peer_server_api_version_header_enforced_and_incompatible_rejected() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mode = Arc::new(std::sync::Mutex::new(Some("0".to_string())));
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = HttpServer::new({
        let mode = mode.clone();
        move || {
            let mode = mode.clone();
            App::new().route(
                "/signaling",
                web::get().to(move |req: HttpRequest, body: web::Payload| {
                    let mode = mode.clone();
                    async move {
                        let (mut response, session, _stream) = actix_ws::handle(&req, body)?;
                        if let Some(val) = mode.lock().unwrap().clone() {
                            response.headers_mut().insert(
                                actix_web::http::header::HeaderName::from_static(
                                    "x-lcxbox-server-api-version",
                                ),
                                actix_web::http::header::HeaderValue::from_str(&val).unwrap(),
                            );
                        }
                        actix_web::rt::spawn(async move {
                            let _ = session.close(None).await;
                        });
                        Ok::<_, actix_web::Error>(response)
                    }
                }),
            )
        }
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let control = server.handle();
    actix_web::rt::spawn(server);

    let (ctx, _unrelated) = tests::make_router_ctx().await;
    seed_settings_for_proxy(&ctx).await;

    for bad in ["0", "not-a-number"] {
        *mode.lock().unwrap() = Some(bad.to_string());
        let err = maintain_proxy_connection(
            ctx.settings.clone(),
            &ctx,
            format!("ws://{address}/signaling"),
            "test-token".into(),
            LinkStateHandle::None,
            None,
            RemoteAccessCentralLink::RemoteSignal,
            &Default::default(),
            Arc::default(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("WebSocket connect failed"),
            "{bad}: {err}"
        );
    }

    *mode.lock().unwrap() = Some("1".to_string());
    let outcome = maintain_proxy_connection(
        ctx.settings.clone(),
        &ctx,
        format!("ws://{address}/signaling"),
        "test-token".into(),
        LinkStateHandle::None,
        None,
        RemoteAccessCentralLink::RemoteSignal,
        &Default::default(),
        Arc::default(),
    )
    .await
    .unwrap();
    assert_eq!(outcome, ProxyConnectionOutcome::Closed);

    control.stop(false).await;
}

#[actix_web::test]
async fn manager_heartbeat_127_stops_cleans_pty_and_sessions_while_wrong_request_id_ignored() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let pty_bound = web::Data::new(Notify::new());
    let server = HttpServer::new({
        let pty_bound = pty_bound.clone();
        move || {
            App::new().app_data(pty_bound.clone()).route(
                "/signaling",
                web::get().to(
                    |req: HttpRequest, body: web::Payload, pty_bound: web::Data<Notify>| async move {
                        let (mut response, mut session, mut stream) = actix_ws::handle(&req, body)?;
                        response.headers_mut().insert(
                            actix_web::http::header::HeaderName::from_static("x-lcxbox-server-api-version"),
                            actix_web::http::header::HeaderValue::from_static("1"),
                        );
                        actix_web::rt::spawn(async move {
                            while let Some(Ok(actix_ws::Message::Text(text))) = stream.next().await {
                                if let Ok(model) = serde_json::from_str::<SignalingModel>(&text)
                                    && model.signaling_type == SignalingType::SendHeartbeat
                                {
                                    // Wrong request_id must be ignored by correlated heartbeat handler.
                                    let wrong = SignalingModel::error(
                                        "wrong-heartbeat-id",
                                        SignalingType::HeartbeatAcknowledged,
                                        None,
                                        None,
                                        DeskErrorCode::CLIENT_VERSION_REJECTED,
                                        "wrong id",
                                    )
                                    .unwrap();
                                    let _ = session.text(serde_json::to_string(&wrong).unwrap()).await;

                                    pty_bound.notified().await;
                                    let matched = SignalingModel::error(
                                        &model.request_id,
                                        SignalingType::HeartbeatAcknowledged,
                                        None,
                                        None,
                                        DeskErrorCode::CLIENT_VERSION_REJECTED,
                                        "blocked by central policy",
                                    )
                                    .unwrap();
                                    let _ = session.text(serde_json::to_string(&matched).unwrap()).await;
                                    break;
                                }
                            }
                            let _ = session.close(None).await;
                        });
                        Ok::<_, actix_web::Error>(response)
                    },
                ),
            )
        }
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let control = server.handle();
    actix_web::rt::spawn(server);

    let (ctx, _unrelated) = tests::make_router_ctx().await;
    seed_settings_for_proxy(&ctx).await;

    let scopes = crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry::default();
    let fp =
        crate::daemon::manager_credential_scope::CredentialFingerprint::from_token("manager-token");
    ctx.pc_registry
        .record_admission_with_origin(
            "mgr-webrtc",
            crate::daemon::pc_manager::Admission::OwnerFull,
            crate::daemon::pc_manager::AdmissionOrigin::Manager(fp.clone()),
        )
        .await;
    ctx.pc_registry
        .record_admission_with_origin(
            "mgr-term",
            crate::daemon::pc_manager::Admission::OwnerFull,
            crate::daemon::pc_manager::AdmissionOrigin::Manager(fp),
        )
        .await;
    ctx.pc_registry.mark_terminal_connection("mgr-term").await;

    let carriers = Arc::new(crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry::new());
    let manager_state = Arc::new(ManagerLinkState::new());
    let (pty_link_tx, pty_link_rx) = tokio::sync::oneshot::channel();
    let (pty_ctrl_tx, mut pty_ctrl_rx) = tokio::sync::mpsc::channel(4);

    let proxy = actix_web::rt::spawn({
        let ctx = ctx.clone();
        let scopes = scopes.clone();
        let carriers = carriers.clone();
        let manager_state = manager_state.clone();
        async move {
            maintain_proxy_connection_with_pty_link_for_test(
                ctx.settings.clone(),
                &ctx,
                format!("ws://{address}/signaling"),
                "manager-token".into(),
                LinkStateHandle::Manager(manager_state),
                None,
                RemoteAccessCentralLink::Manager,
                &scopes,
                carriers,
                pty_link_tx,
            )
            .await
            .unwrap()
        }
    });

    let pty_link_id = pty_link_rx.await.unwrap();
    carriers.bind_daemon_test_entry(pty_link_id, "pty-stream-1", pty_ctrl_tx);
    assert_eq!(carriers.count(), 1);
    pty_bound.notify_one();

    let outcome = tokio::time::timeout(Duration::from_secs(5), proxy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        ProxyConnectionOutcome::FatalReject {
            error_code: DeskErrorCode::CLIENT_VERSION_REJECTED.code(),
            message: "blocked by central policy".into(),
        }
    );
    assert_eq!(carriers.count(), 0);
    assert!(matches!(
        pty_ctrl_rx.try_recv(),
        Ok(desk_agent_protocol::exec_pty_wire::PtyWireFrame::Cancel(_))
    ));
    assert!(ctx.pc_registry.admission("mgr-webrtc").await.is_none());
    assert!(ctx.pc_registry.admission("mgr-term").await.is_none());
    assert!(!ctx.pc_registry.is_terminal_connection("mgr-term").await);
    assert_eq!(
        manager_state.snapshot().await.map(|s| s.error_code),
        Some(DeskErrorCode::CLIENT_VERSION_REJECTED.code())
    );

    control.stop(false).await;
}

#[actix_web::test]
async fn oss_remote_signaling_126_stops_cleans_pty_and_sessions_without_touching_manager() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let pty_bound = web::Data::new(Notify::new());
    let server = HttpServer::new({
        let pty_bound = pty_bound.clone();
        move || {
            App::new().app_data(pty_bound.clone()).route(
                "/signaling",
                web::get().to(
                    |req: HttpRequest, body: web::Payload, pty_bound: web::Data<Notify>| async move {
                        let (response, mut session, _stream) = actix_ws::handle(&req, body)?;
                        actix_web::rt::spawn(async move {
                            // Spoofed peer Error(126) must be ignored.
                            let spoofed = SignalingModel::error(
                                "spoof",
                                SignalingType::Error,
                                Some("peer-1".into()),
                                None,
                                DeskErrorCode::CLIENT_VERSION_UNSUPPORTED,
                                "spoofed",
                            )
                            .unwrap();
                            let _ = session.text(serde_json::to_string(&spoofed).unwrap()).await;

                            pty_bound.notified().await;
                            // Server Error(126) stops OSS link cleanly.
                            let real_126 = SignalingModel::error(
                                "srv",
                                SignalingType::Error,
                                None,
                                None,
                                DeskErrorCode::CLIENT_VERSION_UNSUPPORTED,
                                "upgrade oss host",
                            )
                            .unwrap();
                            let _ = session
                                .text(serde_json::to_string(&real_126).unwrap())
                                .await;
                            let _ = session.close(None).await;
                        });
                        Ok::<_, actix_web::Error>(response)
                    },
                ),
            )
        }
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let control = server.handle();
    actix_web::rt::spawn(server);

    let (ctx, _unrelated) = tests::make_router_ctx().await;
    seed_settings_for_proxy(&ctx).await;

    let mgr_fp = crate::daemon::manager_credential_scope::CredentialFingerprint::from_token("mgr");
    ctx.pc_registry
        .record_admission_with_origin(
            "mgr-stays",
            crate::daemon::pc_manager::Admission::OwnerFull,
            crate::daemon::pc_manager::AdmissionOrigin::Manager(mgr_fp),
        )
        .await;
    ctx.pc_registry
        .record_admission_with_origin(
            "oss-session",
            crate::daemon::pc_manager::Admission::OwnerFull,
            crate::daemon::pc_manager::AdmissionOrigin::RemoteSignal,
        )
        .await;
    ctx.pc_registry
        .mark_terminal_connection("oss-session")
        .await;

    let carriers = Arc::new(crate::daemon::exec_pty_carrier::ExecPtyCarrierRegistry::new());
    let manager_state = Arc::new(ManagerLinkState::new());
    let remote_state = Arc::new(RemoteSignalingLinkState::new());
    let (pty_link_tx, pty_link_rx) = tokio::sync::oneshot::channel();
    let (pty_ctrl_tx, mut pty_ctrl_rx) = tokio::sync::mpsc::channel(4);

    let proxy = actix_web::rt::spawn({
        let ctx = ctx.clone();
        let carriers = carriers.clone();
        let remote_state = remote_state.clone();
        async move {
            maintain_proxy_connection_with_pty_link_for_test(
                ctx.settings.clone(),
                &ctx,
                format!("ws://{address}/signaling"),
                "oss-token".into(),
                LinkStateHandle::RemoteSignal(remote_state),
                None,
                RemoteAccessCentralLink::RemoteSignal,
                &Default::default(),
                carriers,
                pty_link_tx,
            )
            .await
            .unwrap()
        }
    });

    let pty_link_id = pty_link_rx.await.unwrap();
    carriers.bind_daemon_test_entry(pty_link_id, "pty-oss-1", pty_ctrl_tx);
    assert_eq!(carriers.count(), 1);
    pty_bound.notify_one();

    let outcome = tokio::time::timeout(Duration::from_secs(5), proxy)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        ProxyConnectionOutcome::FatalReject {
            error_code: DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code(),
            message: "upgrade oss host".into(),
        }
    );
    assert_eq!(carriers.count(), 0);
    assert!(matches!(
        pty_ctrl_rx.try_recv(),
        Ok(desk_agent_protocol::exec_pty_wire::PtyWireFrame::Cancel(_))
    ));
    assert!(ctx.pc_registry.admission("oss-session").await.is_none());
    assert!(ctx.pc_registry.admission("mgr-stays").await.is_some());
    assert!(manager_state.snapshot().await.is_none());
    assert_eq!(
        remote_state.snapshot().await.map(|s| s.error_code),
        Some(DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code())
    );

    control.stop(false).await;
}

#[actix_web::test]
async fn normal_close_and_metadata_reconnect_preserve_120s_lease_and_active_sessions() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let keep_open = web::Data::new(Notify::new());
    let proof_acked = web::Data::new(Notify::new());
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = HttpServer::new({
        let keep_open = keep_open.clone();
        let proof_acked = proof_acked.clone();
        move || {
            App::new()
                .app_data(keep_open.clone())
                .app_data(proof_acked.clone())
                .route(
                    "/signaling",
                    web::get().to(
                        |req: HttpRequest,
                         body: web::Payload,
                         keep_open: web::Data<Notify>,
                         proof_acked: web::Data<Notify>| async move {
                            let (response, mut session, mut stream) = actix_ws::handle(&req, body)?;
                            actix_web::rt::spawn(async move {
                                // Answer heartbeat with valid proof so the 120s lease becomes active.
                                while let Some(Ok(actix_ws::Message::Text(text))) =
                                    stream.next().await
                                {
                                    if let Ok(model) = serde_json::from_str::<SignalingModel>(&text)
                                        && model.signaling_type == SignalingType::SendHeartbeat
                                    {
                                        let proof = desk_signal_facade::model::credential_heartbeat::ManagerCredentialHeartbeatProof::v1();
                                        let ack = SignalingModel::new(
                                            &model.request_id,
                                            SignalingType::HeartbeatAcknowledged,
                                            None,
                                            None,
                                            Some(serde_json::to_value(proof).unwrap()),
                                            Some(SignalingResponseState::success()),
                                        );
                                        let _ =
                                            session.text(serde_json::to_string(&ack).unwrap()).await;
                                        proof_acked.notify_one();
                                        break;
                                    }
                                }
                                keep_open.notified().await;
                                let _ = session.close(None).await;
                            });
                            Ok::<_, actix_web::Error>(response)
                        },
                    ),
                )
        }
    })
    .workers(1)
    .listen(listener)
    .unwrap()
    .run();
    let control = server.handle();
    actix_web::rt::spawn(server);

    let (mut ctx, _unrelated) = tests::make_router_ctx().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::model::settings::Settings::for_test_config(&dir.path().join("config"));
    cfg.system.get_or_generate_client_id();
    cfg.args.startup_mode = StartupMode::DeskServer;
    let shared = Arc::new(SharedSettings::from(cfg));
    let coordinator = Arc::new(
        crate::model::settings_coordinator::SettingsCoordinator::from_settings(shared.clone())
            .await,
    );
    ctx.settings = web::Data::from(shared);
    ctx.settings_coordinator = coordinator;
    let scopes = crate::daemon::manager_credential_scope::ManagerCredentialScopeRegistry::default();
    let fp =
        crate::daemon::manager_credential_scope::CredentialFingerprint::from_token("manager-token");
    ctx.pc_registry
        .record_admission_with_origin(
            "active-webrtc",
            crate::daemon::pc_manager::Admission::OwnerFull,
            crate::daemon::pc_manager::AdmissionOrigin::Manager(fp),
        )
        .await;

    // 1. Metadata change triggers reconnect -> Closed, lease & active session preserved.
    let task = actix_web::rt::spawn({
        let ctx = ctx.clone();
        let scopes = scopes.clone();
        async move {
            maintain_proxy_connection(
                ctx.settings.clone(),
                &ctx,
                format!("ws://{address}/signaling"),
                "manager-token".into(),
                LinkStateHandle::None,
                None,
                RemoteAccessCentralLink::Manager,
                &scopes,
                Arc::default(),
            )
            .await
            .unwrap()
        }
    });
    proof_acked.notified().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    ctx.settings_coordinator
        .commit(|s| {
            s.ai_policy.max_command_runtime_seconds =
                s.ai_policy.max_command_runtime_seconds.saturating_add(15);
            s.ai_agent.enabled = !s.ai_agent.enabled;
            Ok(())
        })
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome, ProxyConnectionOutcome::Closed);
    assert!(ctx.pc_registry.admission("active-webrtc").await.is_some());

    // Reconnect inherits existing 120s credential deadline & does NOT tear down active session on plain close.
    let reconnected_link = scopes.begin_link("manager-token").await;
    assert!(reconnected_link.has_credential_deadline().await);

    keep_open.notify_waiters();
    control.stop(false).await;
}
