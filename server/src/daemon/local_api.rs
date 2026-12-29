use crate::{
    ApiRouteConfig, ApiSurfaceOpts, api_json_config, configure_api_surface,
    daemon::tauri_ipc::TauriIpcBridge,
    host_control,
    model::settings::{SharedSettings, StartupMode},
    service::signaling::LocalNodeTokenValidator,
};
use actix_service::fn_service;
use actix_web::{App, HttpServer, dev::ServiceResponse, middleware::Logger, web};
use desk_signal::model::SharedConnectionMap;
use desk_signal_facade::service::NodeTokenValidator;
use log::{error, info};
use std::sync::Arc;
use tokio::sync::oneshot;
use utoipa_actix_web::AppExt as _;

pub const SERVICE_API_PORT: u16 = 8082;

/// The frontend's HTML must be revalidated on every load. Without a
/// `Cache-Control` header browsers cache `index.html` heuristically, and
/// after an update a navigation loaded the previous build's bundle
/// (on device 2026-11-20). The bundle files have content hashes in their
/// names, so they can stay cacheable.
async fn revalidate_html(
    req: actix_web::dev::ServiceRequest,
    next: actix_web::middleware::Next<impl actix_web::body::MessageBody>,
) -> Result<actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>, actix_web::Error> {
    let mut response = next.call(req).await?;
    let is_html = response
        .headers()
        .get(actix_web::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    if is_html {
        response.headers_mut().insert(
            actix_web::http::header::CACHE_CONTROL,
            actix_web::http::header::HeaderValue::from_static("no-cache"),
        );
    }
    Ok(response)
}

/// Run the daemon's local HTTP API.
///
/// `host_control_hub` is the Aggregator-mode hub shared between this server and
/// the rest of the daemon. It owns the `/ws/tauri_ipc` (Tauri shell) and
/// `/ws/host_upstream` (worker forwarder) endpoints.
///
/// `ready_tx`, when supplied, is fired exactly once after the HTTP server has
/// successfully bound its listening socket. Workers should not be spawned until
/// the signal arrives so their forwarder ws clients connect on the first try.
#[allow(clippy::too_many_arguments)]
pub async fn run_local_api(
    settings: Arc<SharedSettings>,
    settings_coordinator: Arc<crate::model::settings_coordinator::SettingsCoordinator>,
    tauri_bridge: Arc<TauriIpcBridge>,
    host_control_hub: Arc<host_control::HostControlHub>,
    manager_link_state: Arc<super::manager_link_state::ManagerLinkState>,
    remote_signaling_link_state: Arc<super::remote_signaling_link_state::RemoteSignalingLinkState>,
    support_link_state: Arc<super::support_link_state::SupportLinkState>,
    manager_link_gate: Arc<super::manager_link_gate::ManagerLinkGate>,
    #[cfg(target_os = "linux")]
    session_shell_registry: host_control::session_shell::SessionShellRegistry,
    virtual_display: super::virtual_display::SupervisorSlot,
    ready_tx: Option<oneshot::Sender<()>>,
) -> Result<(), Box<dyn std::error::Error>> {
    info!("ServiceDaemon HTTP server starting on 0.0.0.0:{SERVICE_API_PORT}");

    // Stable cookie-signing key derived from persisted secret (survives daemon restarts)
    let secret_key = settings.read().await.session_cookie_key();

    // Static file path: <exe_dir>/static
    let static_file_path = std::env::current_exe()
        .map(|mut p| {
            p.pop();
            p.push("static");
            p
        })
        .unwrap_or_else(|_| std::path::PathBuf::from("static"));

    if !static_file_path.exists() {
        error!(
            "Frontend static directory not found: {}. \
             Build the vite project and place the output in a 'static/' directory \
             alongside the server binary before installing the service.",
            static_file_path.display()
        );
    }

    let settings_data = web::Data::from(settings.clone());
    let settings_coordinator_data = web::Data::from(settings_coordinator.clone());
    // The embedded OSS signaling indexes each device's current connection by
    // client id, as Default and DeskServer do; without it every device lookup
    // reports the device offline.
    let connection_map = web::Data::new(SharedConnectionMap::new_oss());
    // The same background work as Default; without the main request executor
    // every queued AI Agent request stays queued.
    crate::spawn_signal_background_tasks(&connection_map);
    let tauri_is_admin_data = web::Data::new(Arc::clone(&tauri_bridge.tauri_is_admin));

    let validator: Arc<dyn NodeTokenValidator> = Arc::new(LocalNodeTokenValidator {
        settings: settings_data.clone(),
    });
    let validator_data = web::Data::new(validator);
    let virtual_display_data = web::Data::new(virtual_display);
    let manager_link_state_data = web::Data::new(manager_link_state);
    let remote_signaling_link_state_data = web::Data::new(remote_signaling_link_state);
    let support_link_state_data = web::Data::new(support_link_state);
    let manager_link_gate_data = web::Data::new(manager_link_gate);
    let client_ip_extractor_data = web::Data::new(
        crate::service::client_ip::ClientIpExtractor::from_env()
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?,
    );
    let auth_rate_limiter_data = web::Data::new(Arc::new(
        crate::service::rate_limit::AuthRateLimiter::from_env()
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?,
    ));
    let bootstrap_token_data = web::Data::new(
        crate::service::bootstrap::BootstrapToken::from_env()
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?,
    );

    // Share the bridge's TauriLoginToken clone with the HTTP server so that
    // refresh() calls from the WS handler are visible to the login controller.
    let login_token_data = web::Data::new(Some(tauri_bridge.tauri_login_token.clone()));

    // Build the host-control endpoint state. The Aggregator hub routes between
    // forwarder upstream sessions and the connected Tauri shell.
    let ipc_token = {
        let s = settings.read().await;
        s.system.tauri_ipc_token.clone().unwrap_or_default()
    };
    let endpoint_state_builder = host_control::endpoint::EndpointState::new(
        Arc::clone(&host_control_hub),
        ipc_token,
        tauri_bridge.tauri_login_token.clone(),
    )
    .with_settings(settings_data.clone())
    .with_settings_coordinator(settings_coordinator_data.clone().into_inner())
    .with_tauri_is_admin(Arc::clone(&tauri_bridge.tauri_is_admin));
    #[cfg(target_os = "linux")]
    let endpoint_state_builder =
        endpoint_state_builder.with_session_shell_registry(session_shell_registry);
    let endpoint_state = Arc::new(endpoint_state_builder);

    let route_config = ApiRouteConfig {
        settings: settings_data.clone(),
        tauri_login_token: login_token_data,
        connection_map,
        host_control_hub: web::Data::new(Some(Arc::clone(&host_control_hub))),
        tauri_is_admin: Some(tauri_is_admin_data),
    };

    let recovery = crate::service::recovery::Recovery::new(
        settings.clone(),
        settings_coordinator.clone(),
        None,
    )
    .await;
    crate::service::recovery::native::start(recovery.clone());
    let recovery_data = web::Data::from(recovery);
    let protected_config = settings.read().await.paths().config_file().to_owned();
    let server = HttpServer::new(move || {
        let index_config = protected_config.clone();
        let default_path = static_file_path.clone();
        let rc = route_config.clone();
        let endpoint_state_for_routes = Arc::clone(&endpoint_state);
        let tauri_is_admin = rc.tauri_is_admin.clone();

        App::new()
            .into_utoipa_app()
            .map(|app| app.wrap(Logger::default()))
            .map(|app| app.wrap(actix_web::middleware::from_fn(revalidate_html)))
            // App-level `app_data` (previously mounted inside `configure_api_routes`).
            .app_data(rc.settings.clone())
            .app_data(settings_coordinator_data.clone())
            .app_data(recovery_data.clone())
            .app_data(rc.tauri_login_token.clone())
            .app_data(rc.connection_map.clone())
            .app_data(rc.host_control_hub.clone())
            .app_data(validator_data.clone())
            .app_data(manager_link_state_data.clone())
            .app_data(remote_signaling_link_state_data.clone())
            .app_data(support_link_state_data.clone())
            .app_data(manager_link_gate_data.clone())
            .app_data(client_ip_extractor_data.clone())
            .app_data(auth_rate_limiter_data.clone())
            .app_data(bootstrap_token_data.clone())
            .app_data(virtual_display_data.clone())
            // The daemon hosts no TURN runtime, and says so rather than leaving
            // the runtime endpoints without the state they extract.
            .app_data(actix_web::web::Data::new(
                desk_turn::runtime::TurnRuntimeView::unsupported(),
            ))
            .app_data(api_json_config())
            .configure(move |cfg| {
                if let Some(admin) = tauri_is_admin {
                    cfg.app_data(admin);
                }
            })
            // Host-control `/ws/*` are plain actix (non-utoipa) and depend on
            // runtime endpoint state, so they stay here. Bridge into the inner
            // plain `ServiceConfig` via `.map` (closure must return `inner`).
            .configure(move |cfg| {
                cfg.map(|inner| {
                    host_control::endpoint::register_routes(inner, endpoint_state_for_routes);
                    inner
                });
            })
            // Single source of truth for the HTTP API surface. The daemon serves
            // signaling + file/device-code unconditionally. The signal DB is
            // opened by the daemon bootstrap before this API comes up, so the
            // DB-backed views (including the TURN usage history) are served. The
            // TURN runtime endpoints are registered too, answering "this mode
            // does not relay" from the unsupported runtime view mounted below.
            .configure(|cfg| {
                configure_api_surface(
                    cfg,
                    ApiSurfaceOpts {
                        include_signaling: true,
                        include_device_code: true,
                        has_signal_db: crate::startup_mode_has_signal_db(
                            &StartupMode::ServiceDaemon,
                        ),
                        include_model_usage: true,
                    },
                )
            })
            .into_app()
            .wrap(actix_web::middleware::from_fn(
                crate::service::client_version::enforce_client_version,
            ))
            .wrap(actix_web::middleware::from_fn(
                crate::service::password::enforce_revision,
            ))
            .wrap(crate::session_middleware(secret_key.clone(), false))
            .service(
                crate::service::static_assets::files(
                    static_file_path.clone(),
                    protected_config.clone(),
                )
                .default_handler(fn_service(
                    move |req: actix_web::dev::ServiceRequest| {
                        let (http_req, _) = req.into_parts();
                        let config = index_config.clone();
                        let path = default_path.clone().join("index.html");
                        async move {
                            if crate::service::static_assets::is_vad_asset_path(http_req.path()) {
                                return Ok(ServiceResponse::new(
                                    http_req,
                                    actix_web::HttpResponse::NotFound().body("404 Not Found"),
                                ));
                            }
                            match crate::service::static_assets::open_index(&path, &config) {
                                Ok(file) => {
                                    let resp = file.into_response(&http_req);
                                    Ok(ServiceResponse::new(http_req, resp))
                                }
                                Err(_) => {
                                    let body = format!(
                                        "Frontend assets not found (looked for: {}).\n\
                                         Build the vite project and place the output in a \
                                         'static/' directory alongside the server binary, \
                                         then reinstall the service.",
                                        path.display()
                                    );
                                    let resp = actix_web::HttpResponse::ServiceUnavailable()
                                        .content_type("text/plain; charset=utf-8")
                                        .body(body);
                                    Ok(ServiceResponse::new(http_req, resp))
                                }
                            }
                        }
                    },
                )),
            )
    });
    // The local console's per-user operations (file recovery, sandbox label
    // revocation) identify the calling OS user from the loopback connection,
    // which is only recorded when the server registers this hook.
    #[cfg(windows)]
    let server = server.on_connect(crate::windows_local_user::on_connect);
    let server = server
        .bind(("0.0.0.0", SERVICE_API_PORT))
        .map_err(|e| format!("Failed to bind local API on port {SERVICE_API_PORT}: {e}"))?
        // The daemon owns the process lifecycle. If the API trapped SIGTERM itself,
        // a service stop would end only the API and leave the daemon running.
        .disable_signals()
        .run();

    // Bind succeeded — release any waiter (workers can now connect upstream).
    if let Some(tx) = ready_tx {
        let _ = tx.send(());
    }

    server.await.map_err(|e| {
        error!("Local API server error: {e}");
        Box::new(e) as Box<dyn std::error::Error>
    })
}

#[cfg(test)]
mod tests {
    use super::revalidate_html;
    use actix_web::{
        App, HttpResponse, http::header::CACHE_CONTROL, middleware::from_fn, test, web,
    };

    /// Regression (on device 2026-11-20): after an update, a navigation
    /// reused a heuristically cached `index.html` and loaded the previous
    /// build's bundle.
    #[actix_web::test]
    async fn html_is_revalidated_and_other_responses_are_left_alone() {
        let app = test::init_service(
            App::new()
                .wrap(from_fn(revalidate_html))
                .route(
                    "/page",
                    web::get().to(|| async {
                        HttpResponse::Ok()
                            .content_type("text/html; charset=utf-8")
                            .body("<html></html>")
                    }),
                )
                .route(
                    "/api",
                    web::get().to(|| async { HttpResponse::Ok().json(serde_json::json!({})) }),
                ),
        )
        .await;
        let page =
            test::call_service(&app, test::TestRequest::get().uri("/page").to_request()).await;
        assert_eq!(page.headers().get(CACHE_CONTROL).unwrap(), "no-cache");
        let api = test::call_service(&app, test::TestRequest::get().uri("/api").to_request()).await;
        assert!(api.headers().get(CACHE_CONTROL).is_none());
    }
}
