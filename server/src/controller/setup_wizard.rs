use actix_web::{HttpResponse, get, post, web};
use desk_utils::rest::RestResponse;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    error::DeskError,
    model::{
        settings::{SharedSettings, StartupMode},
        settings_coordinator::SettingsCoordinator,
    },
};

pub const TAG: &str = "SetupWizard";

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub struct SetupWizardStatusDto {
    pub visited: bool,
}

#[utoipa::path(
    tag = TAG,
    summary = "Query whether the post-login setup wizard has been visited",
    responses(
        (status = 200, description = "Setup wizard status", body = RestResponse<SetupWizardStatusDto>),
    ),
)]
#[get("/system/setup-wizard/status")]
pub async fn get_setup_wizard_status(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    let s = settings.read().await;
    super::settings::applicable(s.args.startup_mode != StartupMode::SessionWorker)?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(SetupWizardStatusDto {
            visited: s.system.setup_wizard_visited,
        })),
    )
}

#[utoipa::path(
    tag = TAG,
    summary = "Mark the post-login setup wizard as visited in config.toml",
    responses(
        (status = 200, description = "Setup wizard status updated", body = RestResponse<SetupWizardStatusDto>),
    ),
)]
#[post("/system/setup-wizard/mark-visited")]
pub async fn mark_setup_wizard_visited(
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    {
        let s = settings.read().await;
        super::settings::applicable(s.args.startup_mode != StartupMode::SessionWorker)?;
        if s.system.setup_wizard_visited {
            return Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
                SetupWizardStatusDto { visited: true },
            )));
        }
    }
    coordinator
        .commit(|s| {
            s.system.setup_wizard_visited = true;
            Ok(())
        })
        .await?;
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(SetupWizardStatusDto {
            visited: true,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::{Args, Settings};
    use actix_session::Session;
    use actix_web::{App, cookie::Key, http::StatusCode, test};
    use desk_server_user::model::CurrentUser;
    use desk_server_user::service::UserSessionAccessor;
    use desk_signal_facade::model::code_session::{CODE_SESSION_KEY, CodeSessionCookie};
    use std::sync::Arc;

    async fn setup_state(
        mode: StartupMode,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        web::Data<SharedSettings>,
        web::Data<SettingsCoordinator>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut settings = Settings::for_test_config(&path);
        settings.args.startup_mode = mode;
        settings.user.login_user_name = "owner".to_string();
        settings.user.login_password_hash = Some("hash".to_string());
        let shared = Arc::new(SharedSettings::from(settings));
        let coordinator = Arc::new(SettingsCoordinator::from_settings(Arc::clone(&shared)).await);
        (
            dir,
            path,
            web::Data::from(shared),
            web::Data::from(coordinator),
        )
    }

    #[actix_web::test]
    async fn status_and_mark_visited_persist_to_config_toml_and_reject_worker() {
        let (_dir, path, settings, coordinator) = setup_state(StartupMode::Default).await;
        let app = test::init_service(
            App::new()
                .app_data(settings.clone())
                .app_data(coordinator.clone())
                .service(
                    web::scope("/api")
                        .service(get_setup_wizard_status)
                        .service(mark_setup_wizard_visited),
                ),
        )
        .await;

        let initial: RestResponse<SetupWizardStatusDto> = test::call_and_read_body_json(
            &app,
            test::TestRequest::get()
                .uri("/api/system/setup-wizard/status")
                .to_request(),
        )
        .await;
        assert!(initial.success);
        assert_eq!(initial.data, Some(SetupWizardStatusDto { visited: false }));

        let marked: RestResponse<SetupWizardStatusDto> = test::call_and_read_body_json(
            &app,
            test::TestRequest::post()
                .uri("/api/system/setup-wizard/mark-visited")
                .to_request(),
        )
        .await;
        assert!(marked.success);
        assert_eq!(marked.data, Some(SetupWizardStatusDto { visited: true }));

        // Verify persistence directly on disk so rebuilding the SQLite runtime DB preserves it.
        let reloaded = Settings::open_reader(&Args {
            config_file_path: Some(path),
            ..Default::default()
        })
        .expect("reload config.toml");
        assert!(reloaded.system.setup_wizard_visited);

        // Second mark-visited call is idempotent.
        let again: RestResponse<SetupWizardStatusDto> = test::call_and_read_body_json(
            &app,
            test::TestRequest::post()
                .uri("/api/system/setup-wizard/mark-visited")
                .to_request(),
        )
        .await;
        assert!(again.success);
        assert_eq!(again.data, Some(SetupWizardStatusDto { visited: true }));

        // SessionWorker mode rejects both endpoints.
        settings.write().await.args.startup_mode = StartupMode::SessionWorker;
        let status_worker: RestResponse<SetupWizardStatusDto> = test::call_and_read_body_json(
            &app,
            test::TestRequest::get()
                .uri("/api/system/setup-wizard/status")
                .to_request(),
        )
        .await;
        assert!(!status_worker.success);
        let mark_worker: RestResponse<SetupWizardStatusDto> = test::call_and_read_body_json(
            &app,
            test::TestRequest::post()
                .uri("/api/system/setup-wizard/mark-visited")
                .to_request(),
        )
        .await;
        assert!(!mark_worker.success);
    }

    #[actix_web::test]
    async fn api_surface_guards_wizard_and_verify_connection_routes() {
        use utoipa_actix_web::AppExt;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (_dir, _path, settings, coordinator) = setup_state(StartupMode::Default).await;
        let (utoipa_app, _) = App::new()
            .app_data(settings)
            .app_data(coordinator)
            .wrap(crate::session_middleware(Key::generate(), false))
            .route(
                "/seed-code",
                web::post().to(|session: Session| async move {
                    session
                        .insert(
                            CODE_SESSION_KEY,
                            CodeSessionCookie {
                                code_session_id: "code-1".to_string(),
                                grant_session_id: "grant-1".to_string(),
                                target_connection_id: "dev-1".to_string(),
                            },
                        )
                        .unwrap();
                    HttpResponse::Ok().finish()
                }),
            )
            .route(
                "/seed-owner",
                web::post().to(|session: Session| async move {
                    session
                        .set_current_user(&CurrentUser::new_admin("owner"))
                        .unwrap();
                    HttpResponse::Ok().finish()
                }),
            )
            .into_utoipa_app()
            .configure(|cfg| {
                crate::configure_api_surface(
                    cfg,
                    crate::ApiSurfaceOpts {
                        include_signaling: false,
                        include_device_code: false,
                        has_signal_db: false,
                        include_model_usage: false,
                    },
                );
            })
            .split_for_parts();
        let app = test::init_service(utoipa_app).await;

        let code_resp = test::call_service(
            &app,
            test::TestRequest::post().uri("/seed-code").to_request(),
        )
        .await;
        let code_cookie = code_resp.response().cookies().next().unwrap().into_owned();

        let owner_resp = test::call_service(
            &app,
            test::TestRequest::post().uri("/seed-owner").to_request(),
        )
        .await;
        let owner_cookie = owner_resp.response().cookies().next().unwrap().into_owned();

        let cases = [
            ("GET", "/api/system/setup-wizard/status", None),
            ("POST", "/api/system/setup-wizard/mark-visited", None),
            (
                "POST",
                "/api/connection/verify",
                Some(serde_json::json!({
                    "target": "manager",
                    "input": "169.254.169.254"
                })),
            ),
        ];

        for (method, path, body) in cases {
            let make_req = |cookie: Option<actix_web::cookie::Cookie<'static>>| {
                let mut req = if method == "GET" {
                    test::TestRequest::get().uri(path)
                } else {
                    test::TestRequest::post().uri(path)
                };
                if let Some(payload) = &body {
                    req = req.set_json(payload);
                }
                if let Some(c) = cookie {
                    req = req.cookie(c);
                }
                req.to_request()
            };

            let anon = test::try_call_service(&app, make_req(None))
                .await
                .unwrap_err()
                .error_response();
            assert_eq!(anon.status(), StatusCode::UNAUTHORIZED, "{method} {path}");

            let code = test::try_call_service(&app, make_req(Some(code_cookie.clone())))
                .await
                .unwrap_err()
                .error_response();
            assert_eq!(code.status(), StatusCode::FORBIDDEN, "{method} {path}");

            let owner = test::call_service(&app, make_req(Some(owner_cookie.clone()))).await;
            assert_eq!(owner.status(), StatusCode::OK, "{method} {path}");
        }
    }
}
