//! Device-wide Computer Use configuration, editable by the owner signed in to
//! this device's own web console from any address. Requests must be
//! same-origin (`Origin` equals `Host`). No signaling or manager path.

use actix_web::{HttpRequest, HttpResponse, http::header, post, web};
use desk_utils::rest::RestResponse;

use super::{
    host_readiness::validate_same_origin as validate_owner_request,
    settings::{applicable, has_host},
};
use crate::{
    error::DeskError,
    model::{
        settings::{
            ComputerUseApplicationPolicy, ComputerUseApplicationPolicyUpdate,
            ComputerUseCommunicationPolicy, ComputerUseCommunicationPolicyUpdate,
            ComputerUseSwitches, ComputerUseSwitchesUpdate, SharedSettings,
        },
        settings_coordinator::SettingsCoordinator,
    },
};

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Read the local Computer Use application restriction",
    responses((status = 200, body = RestResponse<ComputerUseApplicationPolicy>)),
)]
#[post("/settings/computer-use-applications/query")]
pub async fn query_computer_use_application_policy(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    // POST intentionally requires the same browser Origin boundary as writes.
    validate_owner_request(&req)?;
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(
            settings.computer_use.application_policy(),
        )))
}

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Update the local Computer Use application restriction",
    request_body = ComputerUseApplicationPolicyUpdate,
    responses((status = 200, body = RestResponse<ComputerUseApplicationPolicy>)),
)]
#[post("/settings/computer-use-applications")]
pub async fn update_computer_use_application_policy(
    req: HttpRequest,
    request: web::Json<ComputerUseApplicationPolicyUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    validate_owner_request(&req)?;
    let update = request.into_inner();
    let (_, applied) = coordinator
        .commit_and_read(
            move |settings| {
                applicable(has_host(&settings.args.startup_mode))?;
                settings.computer_use.update_application_policy(update)
            },
            |settings| settings.computer_use.application_policy(),
        )
        .await?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(applied)))
}

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Read the local Computer Use communication switches",
    responses((status = 200, body = RestResponse<ComputerUseCommunicationPolicy>)),
)]
#[post("/settings/computer-use-communication/query")]
pub async fn query_computer_use_communication_policy(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    validate_owner_request(&req)?;
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(
            settings.computer_use.communication_policy(),
        )))
}

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Update the local Computer Use communication switches",
    request_body = ComputerUseCommunicationPolicyUpdate,
    responses((status = 200, body = RestResponse<ComputerUseCommunicationPolicy>)),
)]
#[post("/settings/computer-use-communication")]
pub async fn update_computer_use_communication_policy(
    req: HttpRequest,
    request: web::Json<ComputerUseCommunicationPolicyUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    validate_owner_request(&req)?;
    let update = request.into_inner();
    let (_, applied) = coordinator
        .commit_and_read(
            move |settings| {
                applicable(has_host(&settings.args.startup_mode))?;
                settings.computer_use.update_communication_policy(update)
            },
            |settings| settings.computer_use.communication_policy(),
        )
        .await?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(applied)))
}

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Read the local Computer Use switches",
    responses((status = 200, body = RestResponse<ComputerUseSwitches>)),
)]
#[post("/settings/computer-use/query")]
pub async fn query_computer_use_switches(
    req: HttpRequest,
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    validate_owner_request(&req)?;
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(
            settings.computer_use.switches(),
        )))
}

#[utoipa::path(
    tag = "ComputerUsePolicy",
    summary = "Update the local Computer Use switches",
    request_body = ComputerUseSwitchesUpdate,
    responses((status = 200, body = RestResponse<ComputerUseSwitches>)),
)]
#[post("/settings/computer-use")]
pub async fn update_computer_use_switches(
    req: HttpRequest,
    request: web::Json<ComputerUseSwitchesUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    validate_owner_request(&req)?;
    let update = request.into_inner();
    let (_, applied) = coordinator
        .commit_and_read(
            move |settings| {
                applicable(has_host(&settings.args.startup_mode))?;
                settings.computer_use.update_switches(update)
            },
            |settings| settings.computer_use.switches(),
        )
        .await?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(RestResponse::succeed_with_data(applied)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::Settings;
    use actix_session::{Session, SessionMiddleware, storage::CookieSessionStore};
    use actix_web::{App, cookie::Key, middleware::from_fn, test};
    use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
    use std::sync::Arc;

    async fn login(session: Session) -> HttpResponse {
        session
            .set_current_user(&CurrentUser::new_admin("owner"))
            .unwrap();
        HttpResponse::Ok().finish()
    }

    /// The owner may change these from this device's web console at any
    /// address (on device 2026-11-21: http://192.168.50.5:8082), but only with
    /// a same-origin request: a cross-site page, another port of the same host
    /// or a missing Origin cannot.
    #[actix_web::test]
    async fn owner_policies_require_an_owner_session_and_same_origin_and_use_cas() {
        for kind in ["applications", "communication", "switches"] {
            let communication = kind == "communication";
            let dir = tempfile::tempdir().unwrap();
            let settings = Settings::for_test_config(&dir.path().join("config"));
            let security = settings.security.clone();
            let shared = Arc::new(SharedSettings::from(settings));
            let coordinator = SettingsCoordinator::new(shared.clone(), security);
            let app = test::init_service(
                App::new()
                    .wrap(SessionMiddleware::new(
                        CookieSessionStore::default(),
                        Key::generate(),
                    ))
                    .app_data(web::Data::from(shared.clone()))
                    .app_data(web::Data::new(coordinator))
                    .route("/login", web::post().to(login))
                    .service(
                        web::scope("/api/desk")
                            .wrap(from_fn(crate::controller::user::enforce_device_scope))
                            .service(query_computer_use_communication_policy)
                            .service(update_computer_use_communication_policy)
                            .service(query_computer_use_application_policy)
                            .service(update_computer_use_application_policy)
                            .service(query_computer_use_switches)
                            .service(update_computer_use_switches),
                    ),
            )
            .await;
            let response =
                test::call_service(&app, test::TestRequest::post().uri("/login").to_request())
                    .await;
            let cookie = response.response().cookies().next().unwrap().into_owned();
            let path = match kind {
                "communication" => "/api/desk/settings/computer-use-communication",
                "switches" => "/api/desk/settings/computer-use",
                _ => "/api/desk/settings/computer-use-applications",
            };
            let update = match kind {
                "communication" => serde_json::json!({"expected_revision":0,
                "browser_semantic":true,"communication_handoff":true}),
                "switches" => serde_json::json!({"expected_revision":0,"enabled":false,
                "observe":true,"office_semantic":false,"iwork_semantic":false,
                "generic_semantic_ui":false,"raw_input_fallback":false}),
                _ => serde_json::json!({"expected_revision":0,"allowed_application_paths":[]}),
            };
            let anonymous = test::try_call_service(
                &app,
                test::TestRequest::post()
                    .uri(path)
                    .set_json(&update)
                    .to_request(),
            )
            .await
            .expect_err("anonymous request must be rejected by the owner scope");
            assert_eq!(
                anonymous.error_response().status(),
                actix_web::http::StatusCode::UNAUTHORIZED
            );
            for (peer, host, origin) in [
                ("127.0.0.1:1234", "localhost", Some("http://evil.example")),
                ("127.0.0.1:1234", "localhost", Some("null")),
                (
                    "192.0.2.1:1234",
                    "192.0.2.10:8082",
                    Some("http://192.0.2.10:9000"),
                ),
                (
                    "192.0.2.1:1234",
                    "192.0.2.10:8082",
                    Some("http://evil.example"),
                ),
                ("192.0.2.1:1234", "192.0.2.10:8082", None),
            ] {
                let mut request = test::TestRequest::post()
                    .uri(path)
                    .cookie(cookie.clone())
                    .peer_addr(peer.parse().unwrap())
                    .insert_header((header::HOST, host));
                if let Some(origin) = origin {
                    request = request.insert_header((header::ORIGIN, origin));
                }
                let response =
                    test::call_service(&app, request.set_json(&update).to_request()).await;
                let body: serde_json::Value = test::read_body_json(response).await;
                assert_ne!(
                    body["code"],
                    serde_json::json!(desk_utils::error::DeskErrorCode::SUCCESS)
                );
                assert_eq!(shared.read().await.computer_use.revision, 0);
            }
            // An authenticated owner cannot read or edit device policies
            // through a signaling-only process, even with a valid revision.
            let mode = shared.read().await.args.startup_mode.clone();
            shared.write().await.args.startup_mode = crate::model::settings::StartupMode::Signaling;
            for uri in [format!("{path}/query"), path.to_owned()] {
                let response = test::call_service(
                    &app,
                    test::TestRequest::post()
                        .uri(&uri)
                        .cookie(cookie.clone())
                        .insert_header((header::HOST, "localhost"))
                        .insert_header((header::ORIGIN, "http://localhost"))
                        .set_json(&update)
                        .to_request(),
                )
                .await;
                let body: serde_json::Value = test::read_body_json(response).await;
                assert_eq!(
                    body["code"],
                    serde_json::json!(desk_utils::error::DeskErrorCode::PRECONDITION_FAILED)
                );
                assert!(body["data"].is_null());
            }
            assert_eq!(shared.read().await.computer_use.revision, 0);
            shared.write().await.args.startup_mode = mode;
            // From another machine on the LAN; the second identical update is a
            // stale revision.
            for _ in 0..2 {
                let response = test::call_service(
                    &app,
                    test::TestRequest::post()
                        .uri(path)
                        .cookie(cookie.clone())
                        .peer_addr("192.0.2.1:1234".parse().unwrap())
                        .insert_header((header::HOST, "192.0.2.10:8082"))
                        .insert_header((header::ORIGIN, "http://192.0.2.10:8082"))
                        .set_json(&update)
                        .to_request(),
                )
                .await;
                let body: serde_json::Value = test::read_body_json(response).await;
                if body["data"].is_object() {
                    assert_eq!(body["data"]["revision"], 1);
                    assert_eq!(
                        body["data"].get("enabled").is_some(),
                        kind != "applications"
                    );
                } else {
                    assert_eq!(
                        body["code"],
                        serde_json::json!(desk_utils::error::DeskErrorCode::REVISION_CONFLICT)
                    );
                }
            }
            assert_eq!(shared.read().await.computer_use.revision, 1);
            let saved = shared.read().await.computer_use.clone();
            // The master switch and generic UI default on; only the switches
            // update turns them off.
            assert_eq!(saved.communication_handoff_enabled(), communication);
            assert_eq!(saved.enabled, kind != "switches");
            assert_eq!(saved.generic_semantic_ui, kind != "switches");
        }
    }

    #[actix_web::test]
    async fn the_communication_update_cannot_change_the_master_switch() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::for_test_config(&dir.path().join("config"));
        let security = settings.security.clone();
        let shared = Arc::new(SharedSettings::from(settings));
        let coordinator = SettingsCoordinator::new(shared.clone(), security);
        let app = test::init_service(
            App::new()
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .app_data(web::Data::from(shared.clone()))
                .app_data(web::Data::new(coordinator))
                .route("/login", web::post().to(login))
                .service(
                    web::scope("/api/desk")
                        .wrap(from_fn(crate::controller::user::enforce_device_scope))
                        .service(update_computer_use_communication_policy),
                ),
        )
        .await;
        let response =
            test::call_service(&app, test::TestRequest::post().uri("/login").to_request()).await;
        let cookie = response.response().cookies().next().unwrap().into_owned();
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/api/desk/settings/computer-use-communication")
                .cookie(cookie)
                .peer_addr("127.0.0.1:1234".parse().unwrap())
                .insert_header((header::HOST, "localhost"))
                .insert_header((header::ORIGIN, "http://localhost"))
                .set_json(serde_json::json!({"expected_revision":0,"enabled":false,
                "browser_semantic":false,"communication_handoff":false}))
                .to_request(),
        )
        .await;
        assert!(!response.status().is_success());
        let saved = shared.read().await.computer_use.clone();
        assert!(saved.enabled);
        assert_eq!(saved.revision, 0);
    }
}
