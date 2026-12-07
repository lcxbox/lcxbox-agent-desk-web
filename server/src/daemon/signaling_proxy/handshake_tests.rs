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
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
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
                    manager,
                    None,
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
