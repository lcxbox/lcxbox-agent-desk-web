use std::sync::Arc;

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use log::info;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    error::DeskError,
    model::settings::SharedSettings,
    service::{
        bootstrap::BootstrapToken,
        client_ip::ClientIpExtractor,
        rate_limit::{AuthRateLimiter, BootstrapAttempt},
    },
};

pub const TAG: &str = "System";

#[derive(Serialize, Deserialize, ToSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct InitParams {
    pub username: String,
    pub password: String,
    pub telemetry_consent: bool,
    pub bootstrap_token: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct InitRequirementsDto {
    pub bootstrap_token_required: bool,
}

#[utoipa::path(
    tag = TAG,
    summary = "Query standalone initialization requirements",
    responses(
        (status = 200, description = "Initialization requirements", body = desk_utils::rest::RestResponse<InitRequirementsDto>),
    ),
)]
#[get("/api/init/requirements")]
pub async fn init_requirements(bootstrap: web::Data<BootstrapToken>) -> HttpResponse {
    HttpResponse::Ok().json(desk_utils::rest::RestResponse::succeed_with_data(
        InitRequirementsDto {
            bootstrap_token_required: bootstrap.is_required(),
        },
    ))
}

#[utoipa::path(
    tag = TAG,
    summary = "Initialize system",
    request_body(content = InitParams),
    responses(
        (status = 200, description = "System initialized successfully"),
        (status = 403, description = "System already initialized"),
    ),
)]
#[post("/api/init")]
pub async fn init_system(
    req: HttpRequest,
    request_json: crate::service::password::CredentialJson<InitParams>,
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<crate::model::settings_coordinator::SettingsCoordinator>,
    bootstrap: web::Data<BootstrapToken>,
    client_ip: web::Data<ClientIpExtractor>,
    rate_limiter: web::Data<Arc<AuthRateLimiter>>,
) -> Result<HttpResponse, DeskError> {
    let params = request_json.0;
    if settings.read().await.user.login_password_hash.is_some() {
        return Err(DeskError::new_custom_error(
            desk_utils::error::DeskErrorCode::SYSTEM_ERROR,
            "System is already initialized",
        ));
    }
    match bootstrap.evaluate(
        rate_limiter.get_ref().as_ref(),
        client_ip.network_key(&req),
        params.bootstrap_token.as_deref(),
    ) {
        BootstrapAttempt::Allowed => {}
        BootstrapAttempt::Invalid => {
            return Ok(
                HttpResponse::Ok().json(desk_utils::rest::RestResponse::<()>::failed(
                    desk_utils::error::DeskErrorCode::PERMISSION_ERROR,
                    "Invalid bootstrap token".to_string(),
                )),
            );
        }
        BootstrapAttempt::Limited => {
            return Ok(
                HttpResponse::Ok().json(desk_utils::rest::RestResponse::<()>::failed(
                    desk_utils::error::DeskErrorCode::TOO_MANY_ATTEMPTS,
                    "Too many attempts. Please try again later.".to_string(),
                )),
            );
        }
    }
    let password_hash = crate::service::password::hash(params.password).await?;
    coordinator
        .commit(move |settings| {
            // Checked inside the commit so two first-run requests arriving
            // together cannot both pass the check and each write an account.
            if settings.user.login_password_hash.is_some() {
                return Err(DeskError::new_custom_error(
                    desk_utils::error::DeskErrorCode::SYSTEM_ERROR,
                    "System is already initialized",
                ));
            }
            settings.user.login_user_name = params.username;
            settings.user.login_password_hash = Some(password_hash);
            settings.system.telemetry_consent = Some(params.telemetry_consent);
            Ok(())
        })
        .await?;

    info!("System initialized successfully");
    Ok(HttpResponse::Ok().json(desk_utils::rest::RestResponse::succeed()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::Settings;
    use actix_web::{App, test, web};
    use std::env;

    /// The settings plus the coordinator the handler commits through, sharing
    /// one `SharedSettings` exactly as the running host does.
    async fn create_test_settings() -> (
        web::Data<SharedSettings>,
        web::Data<crate::model::settings_coordinator::SettingsCoordinator>,
    ) {
        let shared = Arc::new(build_test_settings().await);
        let coordinator = Arc::new(
            crate::model::settings_coordinator::SettingsCoordinator::from_settings(Arc::clone(
                &shared,
            ))
            .await,
        );
        (web::Data::from(shared), web::Data::from(coordinator))
    }

    async fn build_test_settings() -> SharedSettings {
        let mut temp_path = env::temp_dir();
        temp_path.push(format!("desk_init_test_{}.toml", uuid::Uuid::new_v4()));
        let mut settings = Settings::for_test_config(&temp_path);
        // Ensure it's not "initialized"
        settings.user.login_password_hash = None;

        SharedSettings::from(settings)
    }

    fn auth_data() -> (
        web::Data<BootstrapToken>,
        web::Data<ClientIpExtractor>,
        web::Data<Arc<AuthRateLimiter>>,
    ) {
        (
            web::Data::new(BootstrapToken::disabled()),
            web::Data::new(ClientIpExtractor::default()),
            web::Data::new(Arc::new(AuthRateLimiter::new(64))),
        )
    }

    #[actix_web::test]
    async fn test_init_system_success() {
        let (settings, coordinator) = create_test_settings().await;
        assert!(
            !settings.read().await.ai_policy.exec_enabled,
            "a device starts with commands off"
        );
        let (bootstrap, client_ip, limiter) = auth_data();
        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator.clone())
                .app_data(bootstrap)
                .app_data(client_ip)
                .app_data(limiter)
                .service(init_system),
        )
        .await;

        let params = InitParams {
            username: "admin".to_string(),
            password: "new_password".to_string(),
            telemetry_consent: true,
            bootstrap_token: None,
        };

        let req = test::TestRequest::post()
            .peer_addr("192.0.2.1:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(&params)
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let body: desk_utils::rest::RestResponse<()> = test::read_body_json(resp).await;
        assert!(body.success);
        let s = settings.read().await;
        assert!(!s.ai_policy.exec_enabled, "commands remain fail-closed");
        assert!(s.system.host_access_indicator_enabled);
        assert!(!s.system.setup_wizard_visited);
        assert!(s.security.allow_remote_control.is_none());
        assert_eq!(s.system.telemetry_consent, Some(true));
    }

    #[actix_web::test]
    async fn rejects_legacy_host_parameters_and_preserves_existing_device_settings() {
        let (settings, coordinator) = create_test_settings().await;
        {
            let mut s = settings.write().await;
            s.args.startup_mode = crate::model::settings::StartupMode::Signaling;
            s.system.manager_api_token = Some("existing".into());
            s.ai_policy.exec_enabled = true;
        }
        let (bootstrap, client_ip, limiter) = auth_data();
        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator)
                .app_data(bootstrap)
                .app_data(client_ip)
                .app_data(limiter)
                .service(init_requirements)
                .service(init_system),
        )
        .await;
        let req = test::TestRequest::get()
            .uri("/api/init/requirements")
            .to_request();
        let requirements: serde_json::Value = test::call_and_read_body_json(&app, req).await;
        assert!(requirements["data"].get("host_required").is_none());
        assert_eq!(requirements["data"]["bootstrap_token_required"], false);

        let with_host = serde_json::json!({
            "username": "admin",
            "password": "new_password",
            "telemetry_consent": false,
            "host": {"host_access_indicator_enabled": true, "ai_exec_enabled": false}
        });
        let req = test::TestRequest::post()
            .uri("/api/init")
            .peer_addr("192.0.2.1:1234".parse().unwrap())
            .set_json(&with_host)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::BAD_REQUEST);
        assert!(settings.read().await.user.login_password_hash.is_none());

        let clean = serde_json::json!({
            "username": "admin",
            "password": "new_password",
            "telemetry_consent": false
        });
        let req = test::TestRequest::post()
            .uri("/api/init")
            .peer_addr("192.0.2.1:1234".parse().unwrap())
            .set_json(&clean)
            .to_request();
        let result: serde_json::Value = test::call_and_read_body_json(&app, req).await;
        assert_eq!(result["success"], true, "{result}");
        let s = settings.read().await;
        assert!(s.user.login_password_hash.is_some());
        assert!(s.ai_policy.exec_enabled);
        assert_eq!(s.system.manager_api_token.as_deref(), Some("existing"));
    }

    #[actix_web::test]
    async fn requirements_reports_token_gate_without_leaking_the_token() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(BootstrapToken::required("secret-token")))
                .service(init_requirements),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/api/init/requirements")
                .to_request(),
        )
        .await;
        let body: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(body["data"]["bootstrap_token_required"], true);
        assert!(!body.to_string().contains("secret-token"));
    }

    #[actix_web::test]
    async fn bootstrap_gate_rejects_wrong_token_before_initialization_side_effects() {
        let (settings, coordinator) = create_test_settings().await;
        let limiter = web::Data::new(Arc::new(AuthRateLimiter::new(64)));
        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator)
                .app_data(web::Data::new(BootstrapToken::required("correct-token")))
                .app_data(web::Data::new(ClientIpExtractor::default()))
                .app_data(limiter)
                .service(init_system),
        )
        .await;
        let mut params = InitParams {
            username: "admin".to_string(),
            password: "new_password".to_string(),
            telemetry_consent: false,
            bootstrap_token: Some("wrong-token".to_string()),
        };
        let wrong = test::TestRequest::post()
            .peer_addr("192.0.2.10:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(&params)
            .to_request();
        let body: desk_utils::rest::RestResponse<()> =
            test::call_and_read_body_json(&app, wrong).await;
        assert_eq!(
            body.code,
            desk_utils::error::DeskErrorCode::PERMISSION_ERROR.code()
        );
        assert!(settings.read().await.user.login_password_hash.is_none());

        params.bootstrap_token = Some("correct-token".to_string());
        let correct = test::TestRequest::post()
            .peer_addr("192.0.2.10:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(&params)
            .to_request();
        let body: desk_utils::rest::RestResponse<()> =
            test::call_and_read_body_json(&app, correct).await;
        assert!(body.success);
        assert!(crate::service::password::matches_sync(
            "new_password",
            settings
                .read()
                .await
                .user
                .login_password_hash
                .as_deref()
                .unwrap()
        ));
    }

    #[actix_web::test]
    async fn concurrent_initialization_commits_exactly_once() {
        let (settings, coordinator) = create_test_settings().await;
        let (bootstrap, client_ip, limiter) = auth_data();
        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator)
                .app_data(bootstrap)
                .app_data(client_ip)
                .app_data(limiter)
                .service(init_system),
        )
        .await;
        let params = |password: &str| InitParams {
            username: "admin".to_string(),
            password: password.to_string(),
            telemetry_consent: false,
            bootstrap_token: None,
        };
        let first = test::TestRequest::post()
            .peer_addr("192.0.2.20:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(params("first-password"))
            .to_request();
        let second = test::TestRequest::post()
            .peer_addr("192.0.2.21:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(params("second-password"))
            .to_request();

        let (first_response, second_response) = tokio::join!(
            test::call_service(&app, first),
            test::call_service(&app, second)
        );
        let first_body: desk_utils::rest::RestResponse<()> =
            test::read_body_json(first_response).await;
        let second_body: desk_utils::rest::RestResponse<()> =
            test::read_body_json(second_response).await;
        assert_eq!(
            [first_body.success, second_body.success]
                .into_iter()
                .filter(|success| *success)
                .count(),
            1
        );
        let settings = settings.read().await;
        let stored = settings.user.login_password_hash.as_deref().unwrap();
        assert_eq!(
            crate::service::password::matches_sync("first-password", stored),
            first_body.success
        );
        assert_eq!(
            crate::service::password::matches_sync("second-password", stored),
            second_body.success
        );
    }

    #[actix_web::test]
    async fn test_init_system_already_initialized() {
        let (settings, coordinator) = create_test_settings().await;
        let (_, client_ip, limiter) = auth_data();
        {
            let mut s = settings.write().await;
            s.user.login_password_hash =
                Some(crate::service::password::hash_sync("already_set").unwrap());
        }

        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator.clone())
                .app_data(web::Data::new(BootstrapToken::required("correct-token")))
                .app_data(client_ip)
                .app_data(limiter)
                .service(init_system),
        )
        .await;

        let params = InitParams {
            username: "admin".to_string(),
            password: "new_password".to_string(),
            telemetry_consent: false,
            bootstrap_token: Some("wrong-token".to_string()),
        };

        let req = test::TestRequest::post()
            .peer_addr("192.0.2.2:1234".parse().unwrap())
            .uri("/api/init")
            .set_json(&params)
            .to_request();

        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

        let body: desk_utils::rest::RestResponse<()> = test::read_body_json(resp).await;
        assert!(!body.success);
        assert_eq!(
            body.code,
            desk_utils::error::DeskErrorCode::SYSTEM_ERROR.code()
        );
    }
}
