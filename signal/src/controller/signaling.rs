#[cfg(test)]
use desk_signal_facade::model::peer::{
    HostExecCapabilities, PeerInfo, ServerRegistration, SignalingPeer,
};
use std::sync::Arc;

use actix_session::Session;
use actix_web::{HttpRequest, HttpResponse, get, rt, web};
use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
use desk_signal_facade::{
    model::{
        auth_context::AuthContext,
        code_session::{CODE_SESSION_KEY, CodeSessionCookie},
        probe::{SIGNALING_PROBE_HEADER, SIGNALING_PROBE_HEADER_VALUE, is_probe_query},
        signal::{RemoteDeskTypeEnum, TurnProvider},
        version::{
            HEADER_SERVER_API_VERSION, VersionInfo, check_minimum_client_version,
            parse_ws_version_info_and_report,
        },
    },
    service::NodeTokenValidator,
};
use desk_turn::runtime::{LiveTurnProvider, TurnRuntimeView};
use log::{error, info};

use crate::{model::SharedConnectionMap, service::handle_signaling};

pub const TAG: &str = "Signaling";

/// Resolve a cookie-authenticated browser identity from the session: the
/// single-account owner (`CurrentUser`), else a capability-scoped code-session
/// (`CodeSessionCookie`, synthesized into a device-scoped routing identity), else
/// `None` (unauthenticated). The single source of truth for browser identity,
/// shared by the main signaling connection and the terminal WS connection so their
/// owner-vs-code-session adjudication cannot drift (a code-session's ceiling must be
/// enforced identically on both). Returns the routing `CurrentUser` plus the raw
/// `CodeSessionCookie` (so the caller can derive the `AuthContext` via
/// [`browser_auth_context`]).
pub(crate) fn resolve_browser_identity(
    session: &Session,
) -> Result<Option<(CurrentUser, Option<CodeSessionCookie>)>, actix_web::Error> {
    if let Some(u) = session.get_current_user::<CurrentUser>()? {
        Ok(Some((u, None)))
    } else if let Some(cs) = session.get::<CodeSessionCookie>(CODE_SESSION_KEY)? {
        // Synthesize a routing identity that pins signaling to the redeemed target
        // (reusing the device-scoped `forward_to_peer` isolation). Its authority is
        // *not* owner: the capability ceiling is enforced via the code-session
        // `AuthContext` principal downstream, and it is never stored back as a
        // `CurrentUser`, so it cannot reach the owner-only REST surface.
        let mut u = CurrentUser::new_admin("code_session");
        u.access = Some("device_user".to_string());
        u.target_connection_id = Some(cs.target_connection_id.clone());
        Ok(Some((u, Some(cs))))
    } else {
        Ok(None)
    }
}

/// Called only after resolving an authenticated cookie identity. Roles cannot
/// manufacture an owner; nodes receive their context in the token branch.
pub(crate) fn browser_auth_context(code_session: Option<&CodeSessionCookie>) -> AuthContext {
    match code_session {
        Some(cs) => AuthContext::code_session(cs.code_session_id.clone()),
        None => AuthContext::cookie(
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            RemoteDeskTypeEnum::Browser,
        ),
    }
}

/// Result of validating the (optional) node token presented on the signaling
/// query string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenOutcome {
    /// No token was presented.
    Absent,
    /// A non-empty token was presented and validated.
    Valid,
    /// A non-empty token was presented but failed validation.
    Invalid,
}

/// Server-adjudicated authentication outcome for a signaling connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleDecision {
    /// Reject the connection with 401.
    Reject,
    /// Authenticated as a node via a valid token; only Server is admitted.
    Node,
    /// No token presented; authenticate via the session cookie and act as a
    /// `Browser` regardless of any self-reported role.
    Cookie,
}

/// Pure role adjudication: the security-critical core of signaling auth.
///
/// - A valid token admits only a Server node.
/// - A non-empty but invalid token is rejected (NEVER falls back to cookie auth,
///   so a stale token surfaces as 401 instead of a silent Browser downgrade).
/// - No token defers to cookie session auth, which is always `Browser`.
fn adjudicate_role(token: TokenOutcome, reported_type: RemoteDeskTypeEnum) -> RoleDecision {
    match token {
        TokenOutcome::Valid if reported_type == RemoteDeskTypeEnum::Server => RoleDecision::Node,
        TokenOutcome::Valid => RoleDecision::Reject,
        TokenOutcome::Invalid => RoleDecision::Reject,
        TokenOutcome::Absent => RoleDecision::Cookie,
    }
}

/// Resolve the only browser display name that may enter a host authorization
/// stamp. Account names come from the authenticated session; capability-scoped
/// code sessions intentionally remain unnamed.
pub(crate) fn trusted_browser_display_name(
    authenticated_user_name: &str,
    is_code_session: bool,
) -> Option<String> {
    (!is_code_session).then(|| authenticated_user_name.to_string())
}

pub(crate) fn insert_server_api_version_header(res: &mut HttpResponse) {
    let name =
        actix_web::http::header::HeaderName::from_bytes(HEADER_SERVER_API_VERSION.as_bytes())
            .expect("valid server api version header name");
    let value = actix_web::http::header::HeaderValue::from_str(
        &desk_server_version::SERVER_API_VERSION.to_string(),
    )
    .expect("valid server api version header value");
    res.headers_mut().insert(name, value);
}

#[utoipa::path(
    tag = TAG,
    summary = "Open signaling handle and return a WebSocket stream",
    params(VersionInfo, desk_signal_facade::model::peer::PeerQuery,
        ("token" = Option<String>, Query, description = "Node credential, accepted only for Server role; omit for Cookie-authenticated browsers")),
    responses(
        (status = 200, description = "return websocket stream"),
    ),
)]
#[get("/api/desk/signaling")]
#[allow(clippy::too_many_arguments)]
pub async fn open_signaling_handle(
    req: HttpRequest,
    connection_map: web::Data<SharedConnectionMap>,
    session: Session,
    stream: web::Payload,
    turn_runtime: Option<web::Data<TurnRuntimeView>>,
    validator_opt: Option<web::Data<Arc<dyn NodeTokenValidator>>>,
    conn_device_map: Option<web::Data<crate::turn_usage::ConnectionDeviceMap>>,
) -> Result<HttpResponse, actix_web::Error> {
    info!(
        "Incoming signaling request: {} {}",
        req.method(),
        req.path()
    );

    // Adjudicate the connection's role server-side. A self-reported
    // `remote_desk_type` from the client is never trusted: only a node that
    // passes `NodeTokenValidator` is allowed to act as `Server`; every
    // cookie/session connection is forced to `Browser`. This mirrors the
    // manager's contract so both ends behave identically.
    let presented_token =
        desk_signal_facade::model::signaling_credentials::node_token(req.query_string());

    let token_outcome = match &presented_token {
        Err(_) => TokenOutcome::Invalid,
        Ok(None) => TokenOutcome::Absent,
        Ok(Some(token)) => {
            // A non-empty token MUST validate. On failure we deliberately do NOT
            // fall back to cookie auth, so a stale/wrong token surfaces as 401
            // and the client can clear its cache and re-issue, instead of being
            // silently downgraded to a Browser while still holding a cookie.
            let valid = match &validator_opt {
                Some(validator) => validator.validate_node_token(token).await,
                None => false,
            };
            if valid {
                TokenOutcome::Valid
            } else {
                TokenOutcome::Invalid
            }
        }
    };

    // Zero-side-effect connection-verify probe: a `?probe=1` request is answered
    // here, after the token has been authenticated but before any side effect —
    // no WebSocket upgrade, no `handle_signaling` spawn, no device registration,
    // no presence / quota. The marker header proves the response came from a
    // genuine desk signaling endpoint; a valid token yields 200, anything else
    // 401. Cookies are never consulted (the wizard runs before login).
    if is_probe_query(req.query_string()) {
        let status = match token_outcome {
            TokenOutcome::Valid => actix_web::http::StatusCode::OK,
            TokenOutcome::Invalid | TokenOutcome::Absent => {
                actix_web::http::StatusCode::UNAUTHORIZED
            }
        };
        return Ok(HttpResponse::build(status)
            .insert_header((SIGNALING_PROBE_HEADER, SIGNALING_PROBE_HEADER_VALUE))
            .finish());
    }

    let peer_query =
        web::Query::<desk_signal_facade::model::peer::PeerQuery>::from_query(req.query_string())
            .map_err(|_| actix_web::error::ErrorUnauthorized("Invalid peer report"))?
            .into_inner();
    let reported_type = peer_query
        .remote_desk_type
        .unwrap_or(RemoteDeskTypeEnum::Browser);

    let (user, adjudicated_type, code_session) = match adjudicate_role(token_outcome, reported_type)
    {
        RoleDecision::Reject => {
            log::warn!("Invalid node token provided");
            return Err(actix_web::error::ErrorUnauthorized("Unauthorized"));
        }
        RoleDecision::Node => {
            info!("Node token validated successfully");
            (
                CurrentUser::new_admin("server_node"),
                RemoteDeskTypeEnum::Server,
                None,
            )
        }
        RoleDecision::Cookie => {
            // No token: authenticate via the session cookie. Such a connection is
            // always a Browser, regardless of any self-reported role. Owner or
            // code-session is resolved by the shared `resolve_browser_identity`;
            // anything else is rejected — a bare anonymous connection is never
            // admitted here.
            match resolve_browser_identity(&session)? {
                Some((u, code_session)) => (u, RemoteDeskTypeEnum::Browser, code_session),
                None => {
                    log::warn!("User not logged in and no valid node token provided");
                    return Err(actix_web::error::ErrorUnauthorized("Unauthorized"));
                }
            }
        }
    };

    let auth_context = if adjudicated_type == RemoteDeskTypeEnum::Server {
        AuthContext::token_auth(
            crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
            crate::control_authorizer::SINGLE_ACCOUNT_TOKEN_ID,
            RemoteDeskTypeEnum::Server,
        )
    } else {
        browser_auth_context(code_session.as_ref())
    };

    info!("User {} is signaling", user.name);

    let (version_info_opt, client_version_report) =
        parse_ws_version_info_and_report(req.query_string(), req.headers())
            .map_err(actix_web::error::ErrorBadRequest)?;

    let client = peer_query
        .into_peer(
            version_info_opt,
            adjudicated_type,
            trusted_browser_display_name(&user.name, code_session.is_some()),
        )
        .map_err(actix_web::error::ErrorBadRequest)?;

    if let Err(rejection) =
        check_minimum_client_version(adjudicated_type, client_version_report.as_ref())
    {
        let (mut res, mut ws_session, _stream) = actix_ws::handle(&req, stream)?;
        insert_server_api_version_header(&mut res);
        rt::spawn(async move {
            if let Ok(frame) = desk_signal_facade::model::signal::SignalingModel::error(
                &uuid::Uuid::new_v4().to_string(),
                desk_signal_facade::model::signal::SignalingType::Error,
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

    let (mut res, session, stream) = actix_ws::handle(&req, stream)?;
    insert_server_api_version_header(&mut res);

    let stream = stream
        // Raise the per-frame ceiling above the actix-ws 64 KiB default: a chunked
        // `RemoteToolResponse` rides the signaling socket as a single
        // (unfragmented) WS text frame up to `REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT`, which
        // the default would reject with `ProtocolError::Overflow` before
        // continuation aggregation, dropping the edge connection. Mirrors the
        // manager signaling endpoint.
        .max_frame_size(desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT)
        .aggregate_continuations()
        .max_continuation_size(desk_agent_protocol::remote_tool::SIGNALING_FRAME_LIMIT);

    let ip = req
        .connection_info()
        .realip_remote_addr()
        .map(|s| s.to_string());
    // A provider that resolves the runtime per call, so a connection opened
    // before a settings change and one opened after both get credentials the
    // server actually validates against.
    let turn_provider = turn_runtime.as_ref().map(|view| {
        std::sync::Arc::new(LiveTurnProvider::new(view.as_ref().clone()))
            as std::sync::Arc<dyn TurnProvider>
    });

    // start task but don't wait for it
    rt::spawn(async move {
        // receive messages from websocket
        let result = handle_signaling(
            client,
            stream,
            connection_map,
            session,
            user,
            ip,
            turn_provider,
            conn_device_map.map(|d| d.into_inner()),
            code_session,
            auth_context,
        )
        .await;
        if result.is_err() {
            error!("Error handling signaling");
        } else {
            info!("Signaling handle is finished");
        }
    });

    // respond immediately with response connected to WS session
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::App;
    // NOTE: do not `use actix_web::test` — it also imports the `test` attribute
    // macro, which shadows the built-in `#[test]` used by the pure-function tests
    // below. Qualify `actix_web::test::*` at call sites instead.

    /// Test double: accepts exactly one known-good token.
    struct MockValidator {
        good: String,
    }

    impl NodeTokenValidator for MockValidator {
        fn validate_node_token<'a>(
            &'a self,
            token: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            let ok = token == self.good;
            Box::pin(async move { ok })
        }
    }

    fn probe_uri(token: Option<&str>) -> String {
        let mut fields = vec![("probe", "1")];
        if let Some(token) = token {
            fields.push(("token", token));
        }
        format!(
            "/api/desk/signaling?{}",
            serde_urlencoded::to_string(fields).unwrap()
        )
    }

    async fn call_probe(
        connection_map: web::Data<SharedConnectionMap>,
        token: Option<&str>,
    ) -> actix_web::dev::ServiceResponse {
        let validator: Arc<dyn NodeTokenValidator> = Arc::new(MockValidator {
            good: "goodtoken".to_string(),
        });
        let app = actix_web::test::init_service(
            App::new()
                .app_data(connection_map)
                .app_data(web::Data::new(validator))
                .service(open_signaling_handle),
        )
        .await;
        let req = actix_web::test::TestRequest::get()
            .uri(&probe_uri(token))
            .to_request();
        actix_web::test::call_service(&app, req).await
    }

    #[actix_web::test]
    async fn probe_valid_token_returns_200_marker_and_no_side_effects() {
        let connection_map = web::Data::new(SharedConnectionMap::new());
        let resp = call_probe(connection_map.clone(), Some("goodtoken")).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
        assert_eq!(
            resp.headers().get(SIGNALING_PROBE_HEADER).unwrap(),
            SIGNALING_PROBE_HEADER_VALUE
        );
        // Zero side effects: the probe short-circuits before the WS upgrade /
        // `handle_signaling` spawn, so no connection (and thus no device_code /
        // presence entry) is ever registered.
        assert!(connection_map.read().await.is_empty());
    }

    #[actix_web::test]
    async fn probe_invalid_token_returns_401_marker() {
        let connection_map = web::Data::new(SharedConnectionMap::new());
        let resp = call_probe(connection_map.clone(), Some("wrongtoken")).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(SIGNALING_PROBE_HEADER).unwrap(),
            SIGNALING_PROBE_HEADER_VALUE
        );
        assert!(connection_map.read().await.is_empty());
    }

    #[actix_web::test]
    async fn probe_absent_token_returns_401_marker() {
        let connection_map = web::Data::new(SharedConnectionMap::new());
        let resp = call_probe(connection_map.clone(), None).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(SIGNALING_PROBE_HEADER).unwrap(),
            SIGNALING_PROBE_HEADER_VALUE
        );
    }

    /// A chunked Provider response rides the signaling socket as a single
    /// (unfragmented) WS text frame up to `REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT`.
    /// The endpoint raises the codec frame ceiling to `SIGNALING_FRAME_LIMIT`;
    /// the actix-ws 64 KiB default rejects such a frame with
    /// `ProtocolError::Overflow` *before* continuation aggregation, which used to
    /// drop the edge connection and fail the Provider call. Pin the codec contract:
    /// the default rejects the max chunk frame, the raised ceiling accepts it.
    #[test]
    fn signaling_codec_ceiling_accepts_max_provider_chunk_frame() {
        use actix_http::ws::{Codec, Frame, Message, ProtocolError};
        use bytes::BytesMut;
        use desk_agent_protocol::remote_tool::{
            REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT, SIGNALING_FRAME_LIMIT,
        };
        use tokio_util::codec::{Decoder, Encoder};

        // Encode a maximally-sized client text frame onto the wire (client frames
        // are masked, matching what the edge sends).
        let payload = "A".repeat(REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT);
        let mut client = Codec::new().client_mode();
        let mut wire = BytesMut::new();
        client
            .encode(Message::Text(payload.into()), &mut wire)
            .expect("encode client frame");

        // The actix-ws default ceiling (64 KiB) rejects it before aggregation.
        let mut default_codec = Codec::new();
        let mut default_buf = wire.clone();
        assert!(
            matches!(
                default_codec.decode(&mut default_buf),
                Err(ProtocolError::Overflow)
            ),
            "default 64 KiB codec must reject a {REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT}-byte frame"
        );

        // The endpoint's raised ceiling accepts the full frame.
        let mut raised = Codec::new().max_size(SIGNALING_FRAME_LIMIT);
        let mut raised_buf = wire;
        match raised
            .decode(&mut raised_buf)
            .expect("decode under raised ceiling")
        {
            Some(Frame::Text(bytes)) => {
                assert_eq!(bytes.len(), REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT)
            }
            other => panic!("expected a complete text frame, got {other:?}"),
        }
    }

    #[test]
    fn valid_token_authenticates_reported_server_role() {
        // A desk-server host presents a valid token and reports Server: it is
        // admitted as a Server node.
        assert_eq!(
            adjudicate_role(TokenOutcome::Valid, RemoteDeskTypeEnum::Server),
            RoleDecision::Node
        );
    }

    #[test]
    fn valid_token_rejects_browser_role() {
        assert_eq!(
            adjudicate_role(TokenOutcome::Valid, RemoteDeskTypeEnum::Browser),
            RoleDecision::Reject
        );
    }

    #[test]
    fn obsolete_roles_cannot_be_deserialized() {
        for role in ["support", "signal", "manager"] {
            assert!(
                serde_urlencoded::from_str::<desk_signal_facade::model::peer::PeerQuery>(&format!(
                    "remote_desk_type={role}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn invalid_token_is_rejected_and_never_falls_back_to_cookie() {
        // Regression guard for the contract: a non-empty but invalid token must
        // surface as 401 (Reject), NOT be silently downgraded to a cookie/Browser
        // connection — even when the client also self-reports Server.
        assert_eq!(
            adjudicate_role(TokenOutcome::Invalid, RemoteDeskTypeEnum::Server),
            RoleDecision::Reject
        );
        assert_eq!(
            adjudicate_role(TokenOutcome::Invalid, RemoteDeskTypeEnum::Browser),
            RoleDecision::Reject
        );
    }

    #[test]
    fn absent_token_defers_to_cookie_even_when_self_reporting_server() {
        // No token: the connection must go through cookie auth and become a
        // Browser, regardless of a self-reported Server role. It is never
        // admitted as a Server node off a self-report alone.
        assert_eq!(
            adjudicate_role(TokenOutcome::Absent, RemoteDeskTypeEnum::Server),
            RoleDecision::Cookie
        );
        assert_eq!(
            adjudicate_role(TokenOutcome::Absent, RemoteDeskTypeEnum::Browser),
            RoleDecision::Cookie
        );
    }

    #[actix_web::test]
    async fn incomplete_server_report_is_a_protocol_error_without_invalidating_the_credential() {
        use actix_session::{SessionMiddleware, storage::CookieSessionStore};
        let validator: Arc<dyn NodeTokenValidator> = Arc::new(MockValidator {
            good: "goodtoken".into(),
        });
        let connections = web::Data::new(SharedConnectionMap::new());
        let app = actix_web::test::init_service(
            App::new()
                .app_data(connections.clone())
                .app_data(web::Data::new(validator))
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    actix_web::cookie::Key::generate(),
                ))
                .service(open_signaling_handle),
        )
        .await;
        let request = actix_web::test::TestRequest::get().uri("/api/desk/signaling?token=goodtoken&api_version=1&build_number=1&commit_hash=fixture&remote_desk_type=server&client_id=host").to_request();
        let response = actix_web::test::call_service(&app, request).await;
        assert_eq!(response.status(), actix_web::http::StatusCode::BAD_REQUEST);
        let body = actix_web::test::read_body(response).await;
        assert_eq!(body.as_ref(), b"Missing node capabilities");
        assert!(connections.read().await.is_empty());
    }

    #[actix_web::test]
    async fn credential_errors_cannot_downgrade_to_an_owner_cookie() {
        use actix_session::{SessionMiddleware, storage::CookieSessionStore};
        let validator: Arc<dyn NodeTokenValidator> = Arc::new(MockValidator {
            good: "goodtoken".into(),
        });
        let connections = web::Data::new(SharedConnectionMap::new());
        let app = actix_web::test::init_service(
            App::new()
                .app_data(connections.clone())
                .app_data(web::Data::new(validator))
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
                .service(open_signaling_handle),
        )
        .await;
        let login = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri("/fixture-login")
                .to_request(),
        )
        .await;
        let cookie = login.response().cookies().next().unwrap().into_owned();
        let mut vi = SignalingPeer {
            version_info: Some(VersionInfo {
                api_version: 1,
                build_number: 0,
                commit_hash: String::new(),
                debug_build: cfg!(debug_assertions),
            }),
            peer: PeerInfo {
                remote_desk_type: RemoteDeskTypeEnum::Server,
                operation_system: Default::default(),
                display_name: None,
            },
            server: (Some("host".into())).map(|client_id| ServerRegistration {
                client_id,
                exec_capabilities: HostExecCapabilities {
                    available_exec_shells: Vec::new(),
                    exec_pty: false,
                    exec_pty_elevation: false,
                    max_ai_command_runtime_ms: Some(
                        desk_agent_protocol::exec_policy::DEFAULT_TIMEOUT_MS,
                    ),
                    receives_secrets: false,
                },
                ai_agent_settings: desk_agent_protocol::ai_agent::AiAgentSettings {
                    revision: 0,
                    enabled: false,
                },
            }),
        };
        let base = vi.to_query_string().unwrap();
        vi.peer.remote_desk_type = RemoteDeskTypeEnum::Browser;
        let browser = vi.to_query_string().unwrap();
        for query in [
            format!("{base}&token="),
            format!("{base}&token=wrong"),
            format!("{base}&token=goodtoken&token=goodtoken"),
            format!("{base}&token=goodtoken&to%6ben=wrong"),
            format!("{browser}&token=goodtoken"),
            "api_version=invalid&token=goodtoken".into(),
            "token=%GG".into(),
        ] {
            let req = actix_web::test::TestRequest::get()
                .uri(&format!("/api/desk/signaling?{query}"))
                .cookie(cookie.clone())
                .to_request();
            let response = actix_web::test::call_service(&app, req).await;
            assert_eq!(
                response.status(),
                actix_web::http::StatusCode::UNAUTHORIZED,
                "{query}"
            );
        }
        // These are positive routing tests: missing upgrade headers fail only
        // after valid node or owner-cookie authentication reaches the handshake.
        for query in [format!("{base}&token=goodtoken"), base, String::new()] {
            let req = actix_web::test::TestRequest::get()
                .uri(&format!("/api/desk/signaling?{query}"))
                .cookie(cookie.clone())
                .to_request();
            let response = actix_web::test::call_service(&app, req).await;
            assert_eq!(response.status(), actix_web::http::StatusCode::BAD_REQUEST);
        }
        // Probes validate credentials independently of registration metadata.
        for (query, status) in [
            ("probe=1&token=goodtoken&api_version=invalid", 200),
            ("probe=1&token=", 401),
            ("probe=1&token=a&token=b", 401),
        ] {
            let req = actix_web::test::TestRequest::get()
                .uri(&format!("/api/desk/signaling?{query}"))
                .to_request();
            let response = actix_web::test::call_service(&app, req).await;
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response.headers().get(SIGNALING_PROBE_HEADER).unwrap(),
                SIGNALING_PROBE_HEADER_VALUE
            );
        }
        assert!(connections.read().await.is_empty());
    }

    #[test]
    fn browser_identity_never_infers_owner_from_a_node_role() {
        let owner = browser_auth_context(None);
        assert_eq!(
            owner,
            AuthContext::cookie(
                crate::control_authorizer::SINGLE_ACCOUNT_USER_ID,
                RemoteDeskTypeEnum::Browser
            )
        );
        let code = CodeSessionCookie {
            code_session_id: "principal".into(),
            grant_session_id: "grant".into(),
            target_connection_id: "target".into(),
        };
        assert_eq!(
            browser_auth_context(Some(&code)),
            AuthContext::code_session("principal")
        );
    }

    #[test]
    fn authenticated_browser_name_overrides_self_report() {
        let query: desk_signal_facade::model::peer::PeerQuery = serde_urlencoded::from_str("remote_desk_type=server&operation_system=Windows&display_name=spoofed-owner&client_id=host&available_exec_shells=pwsh&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=60000&ai_agent_revision=4&ai_agent_enabled=true").unwrap();
        let peer = query
            .into_peer(
                Some(VersionInfo {
                    api_version: 1,
                    build_number: 1,
                    commit_hash: "fixture".into(),
                    debug_build: false,
                }),
                RemoteDeskTypeEnum::Browser,
                trusted_browser_display_name("real-owner", false),
            )
            .unwrap();
        assert_eq!(peer.peer.display_name.as_deref(), Some("real-owner"));
        assert!(peer.server.is_none());
    }

    #[test]
    fn code_session_browser_has_no_display_name() {
        let query: desk_signal_facade::model::peer::PeerQuery = serde_urlencoded::from_str("remote_desk_type=server&operation_system=Windows&display_name=spoofed-owner&client_id=host&available_exec_shells=pwsh&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=60000&ai_agent_revision=4&ai_agent_enabled=true").unwrap();
        let peer = query
            .into_peer(
                Some(VersionInfo {
                    api_version: 1,
                    build_number: 1,
                    commit_hash: "fixture".into(),
                    debug_build: false,
                }),
                RemoteDeskTypeEnum::Browser,
                trusted_browser_display_name("real-owner", true),
            )
            .unwrap();
        assert_eq!(peer.peer.display_name.as_deref(), None);
        assert!(peer.server.is_none());
    }

    #[test]
    fn authenticated_node_keeps_device_metadata_name() {
        let query: desk_signal_facade::model::peer::PeerQuery = serde_urlencoded::from_str("remote_desk_type=server&operation_system=Windows&display_name=device-name&client_id=host&available_exec_shells=pwsh&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=60000&ai_agent_revision=4&ai_agent_enabled=true").unwrap();
        let peer = query
            .into_peer(
                Some(VersionInfo {
                    api_version: 1,
                    build_number: 1,
                    commit_hash: "fixture".into(),
                    debug_build: false,
                }),
                RemoteDeskTypeEnum::Server,
                trusted_browser_display_name("server_node", false),
            )
            .unwrap();
        assert_eq!(peer.peer.display_name.as_deref(), Some("device-name"));
        assert!(peer.server.is_some());
    }

    #[actix_web::test]
    async fn ws_admission_enforces_strict_version_parse_126_and_upgrade_header() {
        use actix_session::{SessionMiddleware, storage::CookieSessionStore};
        use futures_util::StreamExt;

        let validator: Arc<dyn NodeTokenValidator> = Arc::new(MockValidator {
            good: "goodtoken".into(),
        });
        let connections = web::Data::new(SharedConnectionMap::new());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = actix_web::HttpServer::new({
            let connections = connections.clone();
            let validator = validator.clone();
            move || {
                App::new()
                    .app_data(connections.clone())
                    .app_data(web::Data::new(validator.clone()))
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
                    .service(open_signaling_handle)
            }
        })
        .workers(1)
        .listen(listener)
        .unwrap()
        .run();
        let server_handle = server.handle();
        actix_web::rt::spawn(server);

        let client = awc::Client::new();
        let base_ws = format!("ws://{addr}/api/desk/signaling");
        let base_http = format!("http://{addr}");

        // 1. Partial/duplicate version query fails strictly before WS upgrade (400).
        let partial_res = client
            .get(format!("{base_http}/api/desk/signaling?token=goodtoken&api_version=1&remote_desk_type=server&client_id=h1&available_exec_shells=&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=1000&ai_agent_revision=0&ai_agent_enabled=false"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            partial_res.status(),
            actix_web::http::StatusCode::BAD_REQUEST
        );
        assert!(connections.read().await.is_empty());

        // 2. Host with api_version=0 upgrades with X-Lcxbox-Server-Api-Version: 1,
        // receives Error(126) and closes without registering in `connections`.
        let (ws_resp, mut framed) = client
            .ws(format!("{base_ws}?token=goodtoken&api_version=0&build_number=1&commit_hash=fixture&remote_desk_type=server&client_id=old-host&available_exec_shells=&exec_pty=false&exec_pty_elevation=false&max_ai_command_runtime_ms=1000&ai_agent_revision=0&ai_agent_enabled=false"))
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
            panic!("expected Error(126) text frame, got {msg:?}");
        };
        let err_model: desk_signal_facade::model::signal::SignalingModel =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            err_model.signaling_type,
            desk_signal_facade::model::signal::SignalingType::Error
        );
        assert_eq!(
            err_model.response_state.as_ref().map(|s| s.error_code),
            Some(desk_utils::error::DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code())
        );
        assert!(matches!(
            framed.next().await,
            Some(Ok(awc::ws::Frame::Close(_))) | None
        ));
        assert!(connections.read().await.is_empty());

        // 3. Browser with header api_version=0 receives Error(126) and closes.
        let login_res = client
            .get(format!("{base_http}/fixture-login"))
            .send()
            .await
            .unwrap();
        let cookie = login_res
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let (ws_resp, mut framed) = client
            .ws(format!(
                "{base_ws}?remote_desk_type=browser&operation_system=Web"
            ))
            .set_header("Cookie", cookie)
            .set_header(
                desk_signal_facade::model::version::HEADER_CLIENT_API_VERSION,
                "0",
            )
            .set_header(
                desk_signal_facade::model::version::HEADER_CLIENT_BUILD_NUMBER,
                "5",
            )
            .set_header(desk_signal_facade::model::version::HEADER_CLIENT_OS, "Web")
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
            panic!("expected browser Error(126) text frame");
        };
        let err_model: desk_signal_facade::model::signal::SignalingModel =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            err_model.response_state.as_ref().map(|s| s.error_code),
            Some(desk_utils::error::DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code())
        );
        assert!(connections.read().await.is_empty());

        server_handle.stop(false).await;
    }
}

#[cfg(test)]
mod performance;
