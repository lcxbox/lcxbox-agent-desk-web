//! OSS HTTP client version admission middleware (`126` floor).
//!
//! Reads `X-Lcxbox-*` version headers on incoming HTTP requests, falling back
//! to the authenticated session snapshot (`SESSION_KEY_CLIENT_VERSION_REPORT`)
//! when headers are omitted, and enforces [`check_minimum_client_version`]
//! before invoking route handlers.

use actix_session::{Session, SessionExt};
use actix_web::{
    Error, HttpResponse,
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
};
use desk_server_user::service::SESSION_KEY_USERNAME;
use desk_signal_facade::model::{
    code_session::CODE_SESSION_KEY,
    signal::RemoteDeskTypeEnum,
    version::{ClientVersionReport, check_minimum_client_version, parse_client_version_headers},
};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};

pub(crate) const SESSION_KEY_CLIENT_VERSION_REPORT: &str = "client_version_report";

pub(crate) fn is_version_exempt_path(path: &str) -> bool {
    if path.starts_with("/ws/") || !path.starts_with("/api/") {
        return true;
    }
    matches!(
        path,
        "/api/server_info" | "/api/auth/logout" | "/api/desk/signaling" | "/api/desk/exec-pty"
    ) || path.starts_with("/api/desk/terminal/")
}

fn has_authenticated_session(session: &Session) -> bool {
    let entries = session.entries();
    entries.contains_key(SESSION_KEY_USERNAME) || entries.contains_key(CODE_SESSION_KEY)
}

fn failed_json_response<B: MessageBody>(
    req: ServiceRequest,
    code: DeskErrorCode,
    message: String,
) -> ServiceResponse<EitherBody<B>> {
    let resp = HttpResponse::Ok().json(RestResponse::<()>::failed(code, message));
    req.into_response(resp).map_into_right_body()
}

pub(crate) async fn enforce_client_version<B: MessageBody>(
    req: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<B>>, Error> {
    if is_version_exempt_path(req.path()) {
        return Ok(next.call(req).await?.map_into_left_body());
    }

    let header_report = match parse_client_version_headers(req.headers()) {
        Ok(report) => report,
        Err(error) => {
            return Ok(failed_json_response(
                req,
                DeskErrorCode::INVALID_PARAMS,
                error.to_string(),
            ));
        }
    };

    let session = req.get_session();
    let effective_report = if let Some(report) = header_report {
        Some(report)
    } else if has_authenticated_session(&session) {
        session
            .get::<ClientVersionReport>(SESSION_KEY_CLIENT_VERSION_REPORT)
            .ok()
            .flatten()
    } else {
        None
    };

    if let Err(rejection) =
        check_minimum_client_version(RemoteDeskTypeEnum::Browser, effective_report.as_ref())
    {
        return Ok(failed_json_response(req, rejection.code, rejection.message));
    }

    let res = next.call(req).await?;

    if let Some(report) = header_report {
        let session = res.request().get_session();
        if has_authenticated_session(&session) {
            let current = session
                .get::<ClientVersionReport>(SESSION_KEY_CLIENT_VERSION_REPORT)
                .ok()
                .flatten();
            if current.as_ref() != Some(&report) {
                let _ = session.insert(SESSION_KEY_CLIENT_VERSION_REPORT, report);
            }
        }
    }

    Ok(res.map_into_left_body())
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, HttpResponse, get, test as http_test, web};
    use desk_server_user::service::UserSessionAccessor;
    use desk_signal_facade::model::version::{
        HEADER_CLIENT_API_VERSION, HEADER_CLIENT_BUILD_NUMBER, HEADER_CLIENT_OS,
    };

    #[get("/api/model/usage")]
    async fn protected_model_route() -> HttpResponse {
        HttpResponse::Ok().json(RestResponse::succeed_with_data("ok"))
    }

    #[get("/api/server_info")]
    async fn server_info_route() -> HttpResponse {
        HttpResponse::Ok().json(RestResponse::succeed_with_data("info"))
    }

    #[get("/ws/tauri_ipc")]
    async fn host_ipc_route() -> HttpResponse {
        HttpResponse::Ok().body("ws")
    }

    #[get("/api/auth/logout")]
    async fn logout_route() -> HttpResponse {
        HttpResponse::Ok().json(RestResponse::succeed())
    }

    #[test]
    fn exempt_paths_cover_only_public_ws_and_ipc() {
        assert!(is_version_exempt_path("/ws/tauri_ipc"));
        assert!(is_version_exempt_path("/ws/host_upstream"));
        assert!(is_version_exempt_path("/api/server_info"));
        assert!(is_version_exempt_path("/api/auth/logout"));
        assert!(is_version_exempt_path("/api/desk/signaling"));
        assert!(is_version_exempt_path("/api/desk/exec-pty"));
        assert!(is_version_exempt_path("/api/desk/terminal/conn-1"));
        assert!(is_version_exempt_path("/index.html"));

        assert!(!is_version_exempt_path("/api/model/usage"));
        assert!(!is_version_exempt_path("/api/auth/login"));
        assert!(!is_version_exempt_path("/api/auth/me"));
        assert!(!is_version_exempt_path("/api/desk/terminals/conn-1"));
        assert!(!is_version_exempt_path("/api/desk/settings"));
    }

    #[actix_web::test]
    async fn rejects_unsupported_client_version_and_exempts_ipc_and_server_info() {
        let key = actix_web::cookie::Key::generate();
        let app = http_test::init_service(
            App::new()
                .wrap(actix_web::middleware::from_fn(enforce_client_version))
                .wrap(crate::session_middleware(key, false))
                .service(protected_model_route)
                .service(server_info_route)
                .service(host_ipc_route)
                .service(logout_route),
        )
        .await;

        let req = http_test::TestRequest::get()
            .uri("/api/model/usage")
            .insert_header((HEADER_CLIENT_API_VERSION, "0"))
            .insert_header((HEADER_CLIENT_BUILD_NUMBER, "10"))
            .insert_header((HEADER_CLIENT_OS, "Web"))
            .to_request();
        let resp = http_test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = http_test::read_body_json(resp).await;
        assert_eq!(
            body.get("code").and_then(|v| v.as_i64()),
            Some(i64::from(DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code()))
        );

        let partial = http_test::TestRequest::get()
            .uri("/api/model/usage")
            .insert_header((HEADER_CLIENT_API_VERSION, "1"))
            .to_request();
        let resp = http_test::call_service(&app, partial).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = http_test::read_body_json(resp).await;
        assert_eq!(
            body.get("code").and_then(|v| v.as_i64()),
            Some(i64::from(DeskErrorCode::INVALID_PARAMS.code()))
        );

        // Exempted routes ignore invalid/unsupported client version headers.
        for path in ["/api/server_info", "/ws/tauri_ipc", "/api/auth/logout"] {
            let req = http_test::TestRequest::get()
                .uri(path)
                .insert_header((HEADER_CLIENT_API_VERSION, "0"))
                .insert_header((HEADER_CLIENT_BUILD_NUMBER, "1"))
                .insert_header((HEADER_CLIENT_OS, "Web"))
                .to_request();
            let resp = http_test::call_service(&app, req).await;
            assert_eq!(resp.status(), 200, "path {path} must pass");
            if path != "/ws/tauri_ipc" {
                let body: serde_json::Value = http_test::read_body_json(resp).await;
                assert_eq!(body.get("code").and_then(|v| v.as_i64()), Some(0));
            }
        }
    }

    #[actix_web::test]
    async fn authenticated_session_persists_report_and_enforces_on_subsequent_headerless_requests()
    {
        #[get("/api/auth/test_login")]
        async fn test_login(session: Session) -> HttpResponse {
            session
                .set_current_user(&desk_server_user::model::CurrentUser::new_admin("admin"))
                .unwrap();
            HttpResponse::Ok().json(RestResponse::succeed())
        }

        let key = actix_web::cookie::Key::generate();
        let app = http_test::init_service(
            App::new()
                .wrap(actix_web::middleware::from_fn(enforce_client_version))
                .wrap(crate::session_middleware(key, false))
                .service(test_login)
                .service(protected_model_route),
        )
        .await;

        let login_req = http_test::TestRequest::get()
            .uri("/api/auth/test_login")
            .insert_header((HEADER_CLIENT_API_VERSION, "1"))
            .insert_header((HEADER_CLIENT_BUILD_NUMBER, "42"))
            .insert_header((HEADER_CLIENT_OS, "Web"))
            .to_request();
        let login_resp = http_test::call_service(&app, login_req).await;
        assert_eq!(login_resp.status(), 200);
        let cookie = login_resp.response().cookies().next().unwrap().into_owned();

        // Next request omits version headers; middleware reads snapshot from session.
        let model_req = http_test::TestRequest::get()
            .uri("/api/model/usage")
            .cookie(cookie.clone())
            .to_request();
        let model_resp = http_test::call_service(&app, model_req).await;
        let body: serde_json::Value = http_test::read_body_json(model_resp).await;
        assert_eq!(body.get("code").and_then(|v| v.as_i64()), Some(0));

        // Explicit unsupported header overrides session snapshot and is rejected without overwriting it.
        let bad_req = http_test::TestRequest::get()
            .uri("/api/model/usage")
            .cookie(cookie)
            .insert_header((HEADER_CLIENT_API_VERSION, "0"))
            .insert_header((HEADER_CLIENT_BUILD_NUMBER, "42"))
            .insert_header((HEADER_CLIENT_OS, "Web"))
            .to_request();
        let bad_resp = http_test::call_service(&app, bad_req).await;
        let bad_body: serde_json::Value = http_test::read_body_json(bad_resp).await;
        assert_eq!(
            bad_body.get("code").and_then(|v| v.as_i64()),
            Some(i64::from(DeskErrorCode::CLIENT_VERSION_UNSUPPORTED.code()))
        );
        let _ = web::Bytes::new();
    }
}
