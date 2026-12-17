use crate::controller::signaling::{
    browser_auth_context, insert_server_api_version_header, resolve_browser_identity,
    trusted_browser_display_name,
};
use crate::request_remote_authorizer::DbDeviceGenerationLookup;
use crate::terminal_start_authorizer::SignalTerminalStartAuthorizer;
use crate::{model::SharedConnectionMap, service::SignalingContext};
use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, get, rt, web};
use desk_signal_facade::model::{
    signal::{RemoteDeskTypeEnum, SignalingModel, SignalingType, TurnProvider},
    terminal::{StartTerminalPath, StartTerminalSession},
    version::{check_minimum_client_version, parse_ws_version_info_and_report},
};
use desk_signal_facade::service::{
    CredentialPolicy, RequestRemoteOutcome, TerminalStartAuthorizer,
};
use desk_turn::runtime::{LiveTurnProvider, TurnRuntimeView};
use log::{error, info};
use std::sync::Arc;

use uuid::Uuid;

// Re-export list_terminal from signal-facade's shared controller.
pub use desk_signal_facade::controller::terminal::list_terminal;

pub const TAG: &str = "Terminal";

#[utoipa::path(
    tag = TAG,
    summary = "Open terminal connection",
    params(StartTerminalSession, StartTerminalPath),
    responses(
        (status = 200, description = "return websocket stream"),
    ),
)]
#[get("/terminal/{connection_id}")]
#[allow(clippy::too_many_arguments)] // Independent Actix boundary extractors.
pub async fn open_terminal_session(
    req: HttpRequest,
    path: web::Path<StartTerminalPath>,
    query_list: web::Query<StartTerminalSession>,
    connection_map: web::Data<SharedConnectionMap>,
    session: Session,
    stream: web::Payload,
    turn_runtime: Option<web::Data<TurnRuntimeView>>,
) -> Result<HttpResponse, actix_web::Error> {
    // Resolve the browser identity with the same owner-vs-code-session adjudication
    // as the main signaling connection (shared resolver, no drift): the resulting
    // `AuthContext` is what the terminal-start authorizer stamps the ceiling from.
    let (user, code_session) = match resolve_browser_identity(&session)? {
        Some(identity) => identity,
        None => return Err(actix_web::error::ErrorUnauthorized("User not logged in")),
    };
    let auth_context = browser_auth_context(code_session.as_ref());
    let actor_display_name = trusted_browser_display_name(&user.name, code_session.is_some());
    if query_list.command.is_empty() {
        return Err(actix_web::error::ErrorBadRequest(
            "No terminal command provided",
        ));
    }

    let (version_info_opt, client_version_report) =
        parse_ws_version_info_and_report(req.query_string(), req.headers())
            .map_err(actix_web::error::ErrorBadRequest)?;
    let peer_query =
        web::Query::<desk_signal_facade::model::peer::PeerQuery>::from_query(req.query_string())
            .map_err(|_| actix_web::error::ErrorBadRequest("Invalid browser report"))?
            .into_inner();
    let client_version_info = peer_query
        .into_peer(
            version_info_opt,
            RemoteDeskTypeEnum::Browser,
            actor_display_name,
        )
        .map_err(actix_web::error::ErrorBadRequest)?;

    if let Err(rejection) =
        check_minimum_client_version(RemoteDeskTypeEnum::Browser, client_version_report.as_ref())
    {
        let (mut res, mut ws_session, _stream) = actix_ws::handle(&req, stream)?;
        insert_server_api_version_header(&mut res);
        rt::spawn(async move {
            if let Ok(frame) = SignalingModel::error(
                &Uuid::new_v4().to_string(),
                SignalingType::Error,
                None,
                None,
                rejection.code,
                &rejection.message,
            ) && let Ok(text) = serde_json::to_string(&frame)
            {
                let _ = ws_session.text(text).await;
            }
            let _ = ws_session.close(None).await;
        });
        return Ok(res);
    }

    let to_connection_id = path.connection_id.clone();

    info!("Proxying terminal connection to desk: {}", to_connection_id);
    let (mut res, ws_session, stream) = actix_ws::handle(&req, stream)?;
    insert_server_api_version_header(&mut res);
    let stream = stream
        // Match the signaling endpoint's per-frame ceiling (above the actix-ws
        // 64 KiB default) so a large terminal frame is not rejected with
        // `ProtocolError::Overflow` before continuation aggregation.
        .max_frame_size(desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT)
        .aggregate_continuations()
        .max_continuation_size(desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT);

    let start_terminal_session = query_list.clone().into_inner();

    let connection_map_clone = connection_map.clone();
    let ip = req
        .connection_info()
        .realip_remote_addr()
        .map(|s| s.to_string());

    let random_uuid = Uuid::new_v4();
    let connection_id = String::from(random_uuid);
    let turn_provider = turn_runtime.as_ref().map(|view| {
        std::sync::Arc::new(LiveTurnProvider::new(view.as_ref().clone()))
            as std::sync::Arc<dyn TurnProvider>
    });
    // Handle signaling logic here
    let mut signaling_context = SignalingContext::init(
        connection_id,
        client_version_info,
        connection_map_clone,
        ws_session,
        user,
        ip,
        turn_provider,
        None,
        auth_context,
        CredentialPolicy::Plain,
        desk_server_version::SERVER_API_VERSION,
        None,
    )
    .await?
    // The socket carries only terminal input for the device it was opened on.
    .with_terminal_target(to_connection_id.clone());

    // Build the StartTerminal frame, then stamp it with the caller's capability
    // ceiling exactly like a RequestRemoteAccess (owner -> no ceiling, redeemed code ->
    // its ceiling, else reject). The terminal WS is a distinct connection that never
    // does a RequestRemoteAccess, so this stamp is how the host registers the ceiling,
    // records an admission, and indexes the connection under its grant.
    let start_terminal_command = SignalingModel::new_request(
        SignalingType::StartTerminal,
        Some(to_connection_id.clone()),
        Some(&start_terminal_session),
    )?;
    let terminal_authorizer = SignalTerminalStartAuthorizer::new(
        crate::access_grant::global_access_grant_store(),
        Arc::new(DbDeviceGenerationLookup::new(crate::db::get_db().clone())),
    );
    let stamped_start = match TerminalStartAuthorizer::authorize(
        &terminal_authorizer,
        &signaling_context.connection_state,
        connection_map.get_ref(),
        &start_terminal_command,
    )
    .await
    {
        RequestRemoteOutcome::Forward(model) => model,
        RequestRemoteOutcome::Reject { code, message } => {
            log::warn!(
                "[terminal] StartTerminal denied (code={}): {message}",
                code.code()
            );
            // Drop `signaling_context` (closing the just-upgraded socket) without
            // spawning the handler; the browser sees the terminal WS close.
            return Ok(res);
        }
    };
    signaling_context
        .forward_to_peer(&stamped_start, false)
        .await?;
    signaling_context
        .connection_state
        .terminal_connection_ids
        .write()
        .await
        .insert(
            signaling_context
                .connection_state
                .model
                .connection_id
                .clone(),
        );

    log::info!(
        "Sent start terminal command from {} to peer: {}",
        signaling_context.connection_state.model.connection_id,
        to_connection_id
    );
    rt::spawn(async move {
        let result = signaling_context.do_handle_signaling(stream).await;
        if let Err(e) = result {
            error!("Error handling terminal signaling: {}", e);
        } else {
            info!("Terminal signaling handle is finished");
        }
        // send close terminal command
        let close_terminal_command = SignalingModel::new_request::<()>(
            SignalingType::CloseTerminal,
            Some(to_connection_id.clone()),
            None,
        );

        if let Ok(command) = close_terminal_command {
            signaling_context
                .connection_state
                .terminal_connection_ids
                .write()
                .await
                .remove(&signaling_context.connection_state.model.connection_id);
            if let Err(e) = signaling_context.forward_to_peer(&command, false).await {
                error!("Failed to send close terminal command: {}", e);
            } else {
                info!("Sent close terminal command to peer: {}", to_connection_id);
            }
        }
    });

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_session::{SessionMiddleware, storage::CookieSessionStore};
    use actix_web::{App, HttpServer};
    use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
    use desk_signal_facade::model::version::{
        HEADER_CLIENT_API_VERSION, HEADER_CLIENT_BUILD_NUMBER, HEADER_CLIENT_OS,
        HEADER_SERVER_API_VERSION,
    };
    use futures_util::StreamExt;

    #[actix_web::test]
    async fn terminal_ws_enforces_strict_version_parse_126_and_upgrade_header() {
        let connections = web::Data::new(SharedConnectionMap::new());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = HttpServer::new({
            let connections = connections.clone();
            move || {
                App::new()
                    .app_data(connections.clone())
                    .wrap(
                        SessionMiddleware::builder(
                            CookieSessionStore::default(),
                            actix_web::cookie::Key::generate(),
                        )
                        .cookie_secure(false)
                        .build(),
                    )
                    .route(
                        "/fixture-login",
                        web::get().to(|session: Session| async move {
                            session
                                .set_current_user(&CurrentUser::new_admin("owner"))
                                .unwrap();
                            HttpResponse::Ok().finish()
                        }),
                    )
                    .service(open_terminal_session)
            }
        })
        .workers(1)
        .listen(listener)
        .unwrap()
        .run();
        let server_handle = server.handle();
        actix_web::rt::spawn(server);

        let client = awc::Client::new();
        let login = client
            .get(format!("http://{addr}/fixture-login"))
            .send()
            .await
            .unwrap();
        let cookie = login
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        // Malformed/partial version query returns 400 BAD_REQUEST before WS upgrade.
        let bad = client
            .get(format!(
                "http://{addr}/terminal/target-1?command=bash&api_version=1&remote_desk_type=browser"
            ))
            .insert_header(("Cookie", cookie.clone()))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), actix_web::http::StatusCode::BAD_REQUEST);

        // api_version=0 yields X-Lcxbox-Server-Api-Version: 1, sends Error(126), and closes.
        let (ws_resp, mut framed) = client
            .ws(format!(
                "ws://{addr}/terminal/target-1?command=bash&remote_desk_type=browser"
            ))
            .set_header("Cookie", cookie)
            .set_header(HEADER_CLIENT_API_VERSION, "0")
            .set_header(HEADER_CLIENT_BUILD_NUMBER, "3")
            .set_header(HEADER_CLIENT_OS, "Web")
            .connect()
            .await
            .unwrap();
        assert_eq!(
            ws_resp
                .headers()
                .get(HEADER_SERVER_API_VERSION)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        let msg = framed.next().await.unwrap().unwrap();
        let awc::ws::Frame::Text(bytes) = msg else {
            panic!("expected Error(126) text frame");
        };
        let err_model: SignalingModel = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(err_model.signaling_type, SignalingType::Error);
        assert_eq!(
            err_model.response_state.as_ref().map(|s| s.error_code),
            Some(desk_utils::error::DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code())
        );
        assert!(matches!(
            framed.next().await,
            Some(Ok(awc::ws::Frame::Close(_))) | None
        ));

        server_handle.stop(false).await;
    }
}
