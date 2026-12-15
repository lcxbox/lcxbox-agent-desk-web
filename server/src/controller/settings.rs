use actix_web::{Error as AWError, HttpResponse, get, post, web};
use desk_utils::{error::DeskErrorCode, rest::RestResponse};
use log::info;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use std::sync::Arc;

use crate::daemon::manager_link_gate::ManagerLinkGate;
use crate::daemon::signaling_proxy::manager_link_should_connect;
use crate::host_control::{ApprovalResponse, HostControlHub};
use crate::model::settings::{
    AiAgentSettings, AiAgentSettingsUpdate, AiAgentSettingsUpdateError, AiExecutionPolicyPublic,
    AiExecutionPolicyUpdate, CollectionPolicySettings, CollectionPolicySettingsUpdate, Settings,
    SharedSettings, TurnClientSettings, apply_ai_agent_settings_update,
};
use crate::model::settings_coordinator::SettingsCoordinator;
use crate::service::auto_start::update_auto_start_status;
use crate::service::turn_runtime::TurnRuntimeControl;
use desk_signal_facade::model::auth::EmptyResponseDto;
use desk_signal_facade::model::security_settings::SecuritySettings;
#[cfg(test)]
use desk_turn::model::TurnSettings;

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct TelemetryStatus {
    pub needed: bool,
    pub consented: Option<bool>,
}

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct TelemetryConsent {
    pub consent: bool,
}

mod local;
pub use local::*;

#[utoipa::path(
    tag = "AiModel",
    summary = "Query the edge AI execution policy",
    responses(
        (status = 200, description = "Query AI execution policy successfully", body=RestResponse<AiExecutionPolicyPublic>),
    ),
)]
#[get("/settings/ai-policy")]
pub async fn query_ai_policy_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    let support = crate::worker::exec_pty::runtime_support();
    let public = settings
        .ai_policy
        .public_view(support.exec_pty, support.exec_pty_elevation);
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(public)))
}

#[utoipa::path(
    tag = "AiModel",
    summary = "Update the edge AI execution policy",
    request_body(content = AiExecutionPolicyUpdate),
    responses(
        (status = 200, description = "Update AI execution policy successfully"),
    ),
)]
#[post("/settings/ai-policy")]
pub async fn update_ai_policy_settings(
    request_json: web::Json<AiExecutionPolicyUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let mut params = request_json.into_inner();
    let support = crate::worker::exec_pty::runtime_support();
    if !support.exec_pty_elevation && params.interactive_elevation_enabled == Some(true) {
        params.interactive_elevation_enabled = Some(false);
    }
    coordinator
        .commit(move |settings| {
            applicable(has_host(&settings.args.startup_mode))?;
            settings.ai_policy.apply_update(params);
            Ok(())
        })
        .await?;
    info!("Update AI execution policy successfully");
    Ok(HttpResponse::Ok().finish())
}

#[utoipa::path(
    tag = "AiModel",
    summary = "Query the edge collection policy",
    responses(
        (status = 200, description = "Query collection policy successfully", body=RestResponse<CollectionPolicySettings>),
    ),
)]
#[get("/settings/collection-policy")]
pub async fn query_collection_policy_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    let public = settings.collection_policy.public_view();
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(public)))
}

#[utoipa::path(
    tag = "AiModel",
    summary = "Update the edge collection policy",
    request_body(content = CollectionPolicySettingsUpdate),
    responses(
        (status = 200, description = "Update collection policy successfully"),
    ),
)]
#[post("/settings/collection-policy")]
pub async fn update_collection_policy_settings(
    request_json: web::Json<CollectionPolicySettingsUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let params = request_json.into_inner();
    coordinator
        .commit(move |settings| {
            applicable(has_host(&settings.args.startup_mode))?;
            settings.collection_policy.apply_update(params);
            Ok(())
        })
        .await?;
    Ok(HttpResponse::Ok().finish())
}

#[utoipa::path(
    tag = "AiModel",
    summary = "Query the authoritative device-owned AI Agent switch",
    responses(
        (status = 200, description = "Current device-owned switch and revision", body=RestResponse<AiAgentSettings>),
    ),
)]
#[get("/settings/ai-agent")]
pub async fn query_ai_agent_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(
        settings.read().await.ai_agent,
    )))
}

#[utoipa::path(
    tag = "AiModel",
    summary = "Compare-and-set the authoritative device-owned AI Agent switch",
    request_body(content = AiAgentSettingsUpdate),
    responses(
        (status = 200, description = "Updated snapshot, or REVISION_CONFLICT carrying the current snapshot", body=RestResponse<AiAgentSettings>),
    ),
)]
#[post("/settings/ai-agent")]
pub async fn update_ai_agent_settings(
    request_json: web::Json<AiAgentSettingsUpdate>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let update = request_json.into_inner();
    let conflict = Arc::new(std::sync::Mutex::new(None));
    let conflict_for_commit = conflict.clone();
    let gate = desk_signal::ai_agent_gate::global_ai_agent_gate();
    let result = coordinator
        .commit_with_effect(
            move |settings| {
                settings.ai_agent = match apply_ai_agent_settings_update(settings.ai_agent, update)
                {
                    Ok(next) => next,
                    Err(AiAgentSettingsUpdateError::RevisionConflict(current)) => {
                        *conflict_for_commit
                            .lock()
                            .expect("AI agent conflict snapshot") = Some(current);
                        return crate::error::DeskError::custom_error(
                            DeskErrorCode::REVISION_CONFLICT,
                            "AI Agent settings were modified concurrently; re-read and retry",
                        );
                    }
                    Err(AiAgentSettingsUpdateError::RevisionExhausted) => {
                        return crate::error::DeskError::custom_error(
                            DeskErrorCode::PRECONDITION_FAILED,
                            "AI Agent settings revision is exhausted",
                        );
                    }
                };
                Ok(())
            },
            move |settings| gate.replace(settings.ai_agent),
        )
        .await;

    if let Some(current) = *conflict.lock().expect("AI agent conflict snapshot") {
        return Ok(HttpResponse::Ok().json(RestResponse::failed_with_data(
            DeskErrorCode::REVISION_CONFLICT,
            Some("AI Agent settings were modified concurrently; re-read and retry".into()),
            Some(current),
        )));
    }
    result?;
    let current = desk_signal::ai_agent_gate::global_ai_agent_gate().snapshot();
    info!(
        "Updated AI Agent product switch: revision={}, enabled={}",
        current.revision, current.enabled
    );
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(current)))
}

#[utoipa::path(
    tag = "Telemetry",
    summary = "Query telemetry status",
    responses(
        (status = 200, description = "Query telemetry status successfully", body=RestResponse<TelemetryStatus>),
    ),
)]
#[get("/telemetry/status")]
pub async fn query_telemetry_status(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    let settings = settings.read().await;
    let consented = settings.system.telemetry_consent;
    // needed if consent is None
    let needed = consented.is_none();

    let status = TelemetryStatus { needed, consented };
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(status)))
}

#[utoipa::path(
    tag = "Telemetry",
    summary = "Update telemetry consent",
    request_body(content = TelemetryConsent),
    responses(
        (status = 200, description = "Update telemetry consent successfully", body = RestResponse<EmptyResponseDto>),
    ),
)]
#[post("/telemetry/consent")]
pub async fn update_telemetry_consent(
    requst_json: web::Json<TelemetryConsent>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let params = requst_json.into_inner();
    coordinator
        .commit(move |s| {
            s.system.telemetry_consent = Some(params.consent);
            Ok(())
        })
        .await?;

    info!(
        "Update telemetry consent successfully, consent: {}",
        params.consent
    );
    Ok(HttpResponse::Ok().json(RestResponse::<()>::succeed()))
}

#[utoipa::path(
    tag = "Turn",
    summary = "Regenerate TURN static_auth_secret",
    responses(
        (status = 200, description = "Regenerate TURN static_auth_secret successfully"),
    ),
)]
#[post("/settings/turn/regenerate-secret")]
pub async fn regenerate_turn_secret(
    coordinator: web::Data<SettingsCoordinator>,
    control: Option<web::Data<TurnRuntimeControl>>,
) -> Result<HttpResponse, AWError> {
    coordinator
        .commit_with_effect(
            |s| {
                applicable(crate::service::turn_lifecycle::mode_hosts_turn(
                    &s.args.startup_mode,
                ))?;
                s.turn.static_auth_secret = Some(uuid::Uuid::new_v4().simple().to_string());
                Ok(())
            },
            move |s| {
                if let Some(c) = control {
                    c.apply(&s.turn);
                }
            },
        )
        .await?;

    info!("Regenerate TURN static_auth_secret successfully");
    Ok(HttpResponse::Ok().finish())
}

#[utoipa::path(
    tag = "Security",
    summary = "Query security settings",
    responses(
        (status = 200, description = "Query security settings successfully",
         body = RestResponse<SecuritySettings>),
    ),
)]
#[get("/security-settings")]
pub async fn query_security_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    let security = settings.security.clone();
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(security)))
}

#[utoipa::path(
    tag = "Security",
    summary = "Update security settings",
    request_body(content = SecuritySettings),
    responses(
        (status = 200, description = "Update security settings successfully"),
    ),
)]
#[post("/security-settings")]
pub async fn update_security_settings(
    request_json: web::Json<SecuritySettings>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let params = request_json.into_inner();
    // The commit normalizes an omitted (`None`) approval timeout to the finite
    // default, so an unattended host never keeps inbound control requests
    // hanging; "never" is carried explicitly as the present value `Some(0)`.
    coordinator
        .commit(move |settings| {
            applicable(has_host(&settings.args.startup_mode))?;
            settings.security = params;
            Ok(())
        })
        .await?;
    info!(
        "Update security settings successfully, {:?}",
        coordinator.security()
    );
    Ok(HttpResponse::Ok().finish())
}

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct SecurityApprovalSubmitParams {
    pub req_id: String,
    pub approved: bool,
    pub remember: bool,
}

#[utoipa::path(
    tag = "Security",
    summary = "Submit security approval",
    request_body(content = SecurityApprovalSubmitParams),
    responses(
        (status = 200, description = "Submit security approval successfully"),
    ),
)]
#[post("/security-settings/approval/submit")]
pub async fn submit_security_approval(
    request_json: web::Json<SecurityApprovalSubmitParams>,
    hub: web::Data<Option<Arc<HostControlHub>>>,
) -> Result<HttpResponse, AWError> {
    let params = request_json.into_inner();
    let response = ApprovalResponse {
        approved: params.approved,
        remember: params.remember,
    };

    let dispatched = match hub.as_ref() {
        Some(hub) => hub.submit_approval(&params.req_id, response),
        None => false,
    };

    if !dispatched {
        log::debug!(
            "submit_security_approval: req_id={} not found locally (hub mode={:?})",
            params.req_id,
            hub.as_ref().as_ref().map(|h| h.mode())
        );
    }

    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(true)))
}

#[derive(Serialize, Deserialize, ToSchema, Clone, Debug)]
pub struct ApprovalAckParams {
    pub req_id: String,
}

/// Acknowledge that an approval dialog has mounted and can reach the backend.
///
/// This is the readiness signal for the host-control hub's UI-ready probe (see
/// `HostControlHub::request_approval`). The response `data` is `true` when the
/// request is known to the hub (the dialog should enable its buttons) and
/// `false` when it is unknown (the dialog should show a "not ready" state and
/// must NOT submit — the hub's probe timeout produces the authoritative deny).
/// A stale browser session yields a 401 from the session middleware, which the
/// dialog also treats as "not ready".
#[utoipa::path(
    tag = "Security",
    summary = "Acknowledge security approval dialog readiness",
    request_body(content = ApprovalAckParams),
    responses(
        (status = 200, description = "Acknowledge security approval readiness"),
    ),
)]
#[post("/security-settings/approval/ack")]
pub async fn ack_security_approval(
    request_json: web::Json<ApprovalAckParams>,
    hub: web::Data<Option<Arc<HostControlHub>>>,
) -> Result<HttpResponse, AWError> {
    let params = request_json.into_inner();
    let ready = match hub.as_ref() {
        Some(hub) => hub.notify_approval_ack(&params.req_id),
        None => false,
    };
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(ready)))
}

#[utoipa::path(
    tag = "TurnClient",
    summary = "Query turn client settings",
    responses(
        (status = 200, description = "Query turn client settings successfully", body=RestResponse<TurnClientSettings>),
    ),
)]
#[get("/settings/turn-client")]
pub async fn query_turn_client_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, AWError> {
    let settings = settings.read().await;
    applicable(has_host(&settings.args.startup_mode))?;
    let turn_client_settings = settings.turn_client.clone();
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(turn_client_settings)))
}

#[utoipa::path(
    tag = "TurnClient",
    summary = "Update turn client settings",
    request_body(content = TurnClientSettings),
    responses(
        (status = 200, description = "Update turn client settings successfully"),
    ),
)]
#[post("/settings/turn-client")]
pub async fn update_turn_client_settings(
    request_json: web::Json<TurnClientSettings>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, AWError> {
    let params = request_json.into_inner();
    coordinator
        .commit(move |s| {
            applicable(has_host(&s.args.startup_mode))?;
            s.turn_client = params;
            Ok(())
        })
        .await?;

    info!("Update turn client settings successfully");
    Ok(HttpResponse::Ok().finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_control::HostControlHub;
    use crate::model::security_approval::SecurityPermissionType;
    use crate::model::settings::Settings;
    use actix_web::{App, test};

    /// `GET /settings/ai-policy` returns the edge execution policy (the local
    /// command switch). It carries no secret.
    #[actix_web::test]
    async fn query_ai_policy_settings_returns_the_command_switch() {
        let mut settings = Settings::default();
        settings.ai_policy.exec_enabled = true;
        let shared = web::Data::new(SharedSettings::from(settings));
        let app = test::init_service(
            App::new()
                .app_data(shared.clone())
                .service(query_ai_policy_settings),
        )
        .await;

        let req = test::TestRequest::get()
            .uri("/settings/ai-policy")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["data"]["exec_enabled"].as_bool(), Some(true));
        assert_eq!(body["data"]["exec_pty_enabled"].as_bool(), Some(true));
        assert_eq!(
            body["data"]["interactive_elevation_enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            body["data"]["interactive_elevation_supported"].as_bool(),
            Some(false)
        );
        // The policy has no credential fields to leak.
        assert!(body["data"].get("api_key").is_none());
        assert!(body["data"].get("base_url").is_none());
    }

    /// `POST /settings/ai-policy` applies and persists the command switch.
    /// Unsupported elevation cannot be staged for a future runtime.
    #[actix_web::test]
    async fn update_ai_policy_settings_applies_update() {
        let tmp = std::env::temp_dir().join(format!("lad-pr0-{}.toml", uuid::Uuid::new_v4()));
        let settings = Settings::for_test_config(&tmp);
        let shared = Arc::new(SharedSettings::from(settings));
        let coordinator = web::Data::from(Arc::new(
            SettingsCoordinator::from_settings(Arc::clone(&shared)).await,
        ));
        let ai_policy_changes = coordinator.subscribe_ai_policy();

        let app = test::init_service(
            App::new()
                .app_data(web::Data::from(Arc::clone(&shared)))
                .app_data(coordinator)
                .service(update_ai_policy_settings),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/settings/ai-policy")
            .set_json(AiExecutionPolicyUpdate {
                exec_enabled: Some(true),
                max_concurrent_executions: None,
                max_background_executions: Some(6),
                max_command_runtime_seconds: None,
                exec_pty_enabled: Some(true),
                interactive_elevation_enabled: Some(true),
                windows_sandbox_label_idle_minutes: None,
                allow_secrets_over_lan_plain_ws: Some(true),
            })
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        // The upstream connections hear about the save at once.
        assert!(ai_policy_changes.has_changed().unwrap());

        let stored = shared.read().await;
        assert!(stored.ai_policy.allow_secrets_over_lan_plain_ws);
        assert_eq!(stored.ai_policy.max_background_executions, 6);
        assert!(stored.ai_policy.exec_enabled);
        assert!(stored.ai_policy.exec_pty_enabled);
        assert!(!stored.ai_policy.interactive_elevation_enabled);
        let _ = std::fs::remove_file(&tmp);
    }

    fn hub_data(hub: Option<HostControlHub>) -> web::Data<Option<Arc<HostControlHub>>> {
        web::Data::new(hub.map(Arc::new))
    }

    // A known req_id (here registered as worker-originated) acks as ready.
    #[actix_web::test]
    async fn ack_known_req_returns_ready_true() {
        let hub = HostControlHub::new_aggregator();
        hub.register_upstream_request("r1".to_string(), 1, SecurityPermissionType::Terminal, None);

        let app = test::init_service(
            App::new()
                .app_data(hub_data(Some(hub)))
                .service(ack_security_approval),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/security-settings/approval/ack")
            .set_json(ApprovalAckParams {
                req_id: "r1".to_string(),
            })
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["data"].as_bool(), Some(true));
    }

    // An unknown req_id acks as not-ready (ready:false).
    #[actix_web::test]
    async fn ack_unknown_req_returns_ready_false() {
        let hub = HostControlHub::new_local();
        let app = test::init_service(
            App::new()
                .app_data(hub_data(Some(hub)))
                .service(ack_security_approval),
        )
        .await;

        let req = test::TestRequest::post()
            .uri("/security-settings/approval/ack")
            .set_json(ApprovalAckParams {
                req_id: "ghost".to_string(),
            })
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["data"].as_bool(), Some(false));
    }

    // macOS auto_start is single-source-of-truth: derived from the LaunchAgent
    // plist on read, and OS-applied (not persisted) on write.
    // SystemSettings/Settings have private fields, so these build via Default
    // then assign the public fields under test.
    #[cfg(target_os = "macos")]
    #[actix_web::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn query_settings_derives_auto_start_from_launchagent() {
        // A stale persisted `true` must be overridden by the real plist state.
        let mut s = Settings::default();
        s.system.auto_start = Some(true);
        let shared = web::Data::new(SharedSettings::from(s));
        let app = test::init_service(App::new().app_data(shared).service(query_settings)).await;

        let req = test::TestRequest::get().uri("/settings").to_request();
        let body: RestResponse<SystemView> = test::call_and_read_body_json(&app, req).await;
        // The returned value equals the plist-derived state, not the persisted
        // flag (which would differ in a clean env where no plist exists).
        assert_eq!(
            body.data.unwrap().auto_start,
            Some(crate::macos_agent::is_configured())
        );
    }

    #[cfg(target_os = "macos")]
    #[actix_web::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn update_settings_enable_auto_start_outside_app_dir_fails_without_persisting() {
        // The test binary is not inside /Applications, so enabling auto-start
        // must fail the app-dir guard, return a business error (HTTP 200 + a
        // non-success body code), and must NOT fall through to persisting.
        let shared = Arc::new(settings_with_temp_path());
        let coordinator = web::Data::from(Arc::new(
            SettingsCoordinator::from_settings(Arc::clone(&shared)).await,
        ));
        let gate = web::Data::new(Arc::new(ManagerLinkGate::new(false)));
        let app = test::init_service(
            App::new()
                .app_data(web::Data::from(shared.clone()))
                .app_data(coordinator)
                .app_data(gate)
                .service(update_settings),
        )
        .await;

        let payload = serde_json::json!({"auto_start":true});
        let req = test::TestRequest::patch()
            .uri("/settings")
            .set_json(&payload)
            .to_request();
        let resp = test::call_service(&app, req).await;
        // Business errors are HTTP 200 with the error in the body code.
        assert_eq!(resp.status(), 200);
        let body: RestResponse<()> = test::read_body_json(resp).await;
        assert!(!body.success);
        assert_eq!(body.code, DeskErrorCode::AUTO_START_ERROR.code());
    }

    fn settings_with_temp_path() -> SharedSettings {
        let mut temp_path = std::env::temp_dir();
        temp_path.push(format!("desk_settings_test_{}.toml", uuid::Uuid::new_v4()));
        SharedSettings::from(Settings::for_test_config(&temp_path))
    }

    #[actix_web::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn update_settings_syncs_manager_link_gate() {
        let shared = Arc::new(settings_with_temp_path());
        let coordinator = web::Data::from(Arc::new(
            SettingsCoordinator::from_settings(Arc::clone(&shared)).await,
        ));
        // Gate starts enabled; the update must drive it from the persisted config.
        let gate = Arc::new(ManagerLinkGate::new(true));
        let gate_data = web::Data::new(gate.clone());
        let app = test::init_service(
            App::new()
                .app_data(web::Data::from(shared.clone()))
                .app_data(coordinator)
                .app_data(gate_data)
                .service(update_outbound),
        )
        .await;

        // Configured manager but explicitly disabled -> gate should go false.
        let revision = shared.read().await.outbound_versions.revision(true);
        let req=test::TestRequest::patch().uri("/settings/outbound").set_json(serde_json::json!({
            "manager":{"expected_revision":revision,"url":"wss://manager.example/api/desk/signaling","token":"test-secret"},
            "manager_enabled":false
        })).to_request();
        let body: serde_json::Value = test::call_and_read_body_json(&app, req).await;
        assert_eq!(body["success"], true, "{body}");
        assert!(!body.to_string().contains("test-secret"));
        assert!(!gate.should_connect());
        let current = body["data"]["manager_revision"].clone();
        assert_ne!(current, revision);
        for (rev, success) in [(serde_json::json!(revision), false), (current, true)] {
            let req = test::TestRequest::patch()
                .uri("/settings/outbound")
                .set_json(serde_json::json!({
                    "manager":{"expected_revision":rev},"manager_enabled":null
                }))
                .to_request();
            let body: serde_json::Value = test::call_and_read_body_json(&app, req).await;
            assert_eq!(body["success"], success, "{body}");
            assert!(!body.to_string().contains("test-secret"));
            assert_eq!(gate.should_connect(), success);
        }
        let live = shared.read().await;
        assert_eq!(live.system.manager_enabled, None);
        assert_eq!(live.outbound_versions.manager, 2);
        assert_eq!(live.outbound_versions.signaling, 0);
        assert_eq!(
            live.system.manager_api_token.as_deref(),
            Some("test-secret")
        );
    }

    /// Both endpoints that persist TURN settings must also make the running
    /// service match them. The rotation endpoint is the one that used to save
    /// and stop there, leaving the file and the live server disagreeing about
    /// the secret forever — the running server kept rejecting every credential
    /// signed with the new one.
    #[actix_web::test]
    async fn both_turn_write_endpoints_reach_the_running_service() {
        use crate::model::settings::StartupMode;
        use crate::service::turn_runtime::HostTurnDriver;
        use desk_turn::model::{TurnInterface, TurnTransport};
        use desk_turn::runtime::{TurnIntent, TurnPosture, TurnRuntimeView};
        use desk_turn::supervisor::{BackoffConfig, DesiredState, spawn};
        use std::time::Duration;

        let tmp = std::env::temp_dir().join(format!("lad-turn-{}.toml", uuid::Uuid::new_v4()));
        let settings = Settings::for_test_config(&tmp);
        let shared = web::Data::new(SharedSettings::from(settings));

        let connection_map = web::Data::new(desk_signal::model::SharedConnectionMap::from(
            std::collections::BTreeMap::new(),
        ));
        let (posture_tx, posture_rx) =
            tokio::sync::watch::channel(TurnPosture::new(TurnIntent::NotConfigured));
        // Nothing here accounts for usage; the retirement queue is dropped.
        let (supervisor, _retired) = spawn(
            Arc::new(HostTurnDriver::new(connection_map)),
            DesiredState {
                revision: 0,
                params: None,
            },
            BackoffConfig {
                min: Duration::from_millis(5),
                max: Duration::from_millis(20),
            },
        );
        let view = TurnRuntimeView::new(supervisor.clone(), posture_rx);
        let control = web::Data::new(TurnRuntimeControl::new(
            StartupMode::Default,
            supervisor.clone(),
            posture_tx,
            0,
        ));

        let app = test::init_service(
            App::new()
                .app_data(shared.clone())
                .app_data(web::Data::new(
                    SettingsCoordinator::from_settings(shared.clone().into_inner()).await,
                ))
                .app_data(control.clone())
                .service(update_turn_settings)
                .service(regenerate_turn_secret),
        )
        .await;

        // Nothing is running yet: no interface has been configured.
        assert!(view.runtime().is_none());

        // Saving an interface starts the relay without restarting the process.
        let payload = TurnSettings {
            enable_turn: true,
            interfaces: vec![TurnInterface {
                transport: TurnTransport::UDP,
                listen: "127.0.0.1:0".into(),
                external: "203.0.113.11:3478".into(),
            }],
            ..TurnSettings::default()
        };
        let req = test::TestRequest::patch()
            .uri("/settings/turn")
            .set_json(serde_json::json!({"enable_turn":true,"interfaces":payload.interfaces}))
            .to_request();
        assert!(test::call_service(&app, req).await.status().is_success());
        let running = wait_for_runtime(&view, true)
            .await
            .expect("saving an interface must start the relay");
        assert_eq!(running.settings.interfaces[0].external, "203.0.113.11:3478");
        let before = running.settings.static_auth_secret.clone();

        // Rotating the secret must reach the running server too, and the value
        // it serves with must be the value that was persisted.
        let req = test::TestRequest::post()
            .uri("/settings/turn/regenerate-secret")
            .to_request();
        assert!(test::call_service(&app, req).await.status().is_success());
        let mut rotated = None;
        for _ in 0..200 {
            match view.runtime() {
                Some(current) if current.settings.static_auth_secret != before => {
                    rotated = Some(current);
                    break;
                }
                _ => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        let rotated = rotated.expect("a rotated secret must restart the running server");
        let persisted = shared.read().await.turn.static_auth_secret.clone();
        assert!(persisted.is_some());
        assert_eq!(
            rotated.settings.static_auth_secret, persisted,
            "the server must validate against the secret that was saved"
        );

        supervisor.shutdown().await;
        let _ = std::fs::remove_file(&tmp);
    }

    /// A write nobody could store must not be visible either.
    ///
    /// Editing the live settings before persisting them left a failed save with
    /// three answers in play — the process on the new values, the file on the
    /// old ones, and the relay still serving the old ones — and nothing that
    /// would ever reconcile them. For the rotation endpoint that is permanent:
    /// the process would hand out credentials signed with a secret the running
    /// server never received and the file never recorded.
    #[actix_web::test]
    async fn a_turn_write_that_cannot_be_saved_changes_nothing() {
        // A regular file where a directory would have to be: the save fails on
        // its first step, before anything is written anywhere.
        let blocker =
            std::env::temp_dir().join(format!("lad-turn-blocked-{}", uuid::Uuid::new_v4()));
        std::fs::write(&blocker, b"not a directory").unwrap();
        let mut settings = Settings::for_test_config(&blocker.join("config.toml"));
        settings.turn.realm = "before".into();
        let shared = web::Data::new(SharedSettings::from(settings));

        let app = test::init_service(
            App::new()
                .app_data(shared.clone())
                .app_data(web::Data::new(
                    SettingsCoordinator::from_settings(shared.clone().into_inner()).await,
                ))
                .service(update_turn_settings),
        )
        .await;

        let req = test::TestRequest::patch()
            .uri("/settings/turn")
            .set_json(serde_json::json!({"realm":"after"}))
            .to_request();
        let resp = test::call_service(&app, req).await;
        // A business failure answers 200 and carries the verdict in the body, so
        // the status on its own says nothing.
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(
            body["success"], false,
            "a write that could not be stored must be reported as failed"
        );

        assert_eq!(
            shared.read().await.turn.realm,
            "before",
            "the process must still agree with the file it failed to write"
        );

        let _ = std::fs::remove_file(&blocker);
    }

    /// Wait until a runtime is (or is no longer) published.
    async fn wait_for_runtime(
        view: &desk_turn::runtime::TurnRuntimeView,
        present: bool,
    ) -> Option<Arc<desk_turn::model::TurnApiState>> {
        for _ in 0..200 {
            let runtime = view.runtime();
            if runtime.is_some() == present {
                return runtime;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("runtime presence never became {present}");
    }
}
