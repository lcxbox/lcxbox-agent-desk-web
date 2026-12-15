//! Unified access-grant code redemption for the open-source portable server.
//!
//! This replaces the legacy device-code "login" that minted a full-admin session
//! for anyone holding a code. A redeemer is now a **capability-scoped**
//! code-session, not the owner: redemption mints an access grant carrying the
//! code's ceiling and stores a code-session identity (a server-minted principal)
//! in an encrypted session cookie. The signaling plane stamps the code's ceiling
//! on that session's RequestRemoteAccess frames, and the REST plane (via
//! `enforce_device_scope`) restricts it to its redeemed target's
//! capability-carrier endpoints. Settings, system info, service management and
//! every other owner-plane surface stay out of reach.
//!
//! Redemption is only meaningful on a trusted-central topology (the portable
//! `Default` mode, where the browser, embedded signal and host are one trusted
//! unit). On any other topology it is hard-rejected **before** the code is
//! resolved, so a code is never enumerated or a target leaked off-topology.

use actix_session::Session;
use actix_web::{Error as AWError, HttpRequest, HttpResponse, post, web};
use std::sync::Arc;

use desk_signal_facade::grant::{AccessGrantStore, GrantPrincipal, GrantSessionRecord};
use desk_signal_facade::model::code_session::{CODE_SESSION_KEY, CodeSessionCookie};
use desk_signal_facade::model::security_settings::SecuritySettings;
use desk_utils::error::DeskErrorCode;
use desk_utils::rest::RestResponse;

use crate::{
    model::settings::SharedSettings,
    service::{
        client_ip::ClientIpExtractor,
        rate_limit::{AuthRateLimiter, QuotaDecision},
    },
};

/// Server-minted code-session principal length (characters). High-entropy so a
/// principal cannot be guessed by another anonymous session.
const CODE_SESSION_ID_LEN: usize = 32;

pub const TAG: &str = "Auth";

#[derive(serde::Deserialize, utoipa::ToSchema)]
pub struct RedeemCodeParams {
    /// The access-grant code (device code or support code) to redeem.
    pub code: String,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct RedeemCodeResult {
    /// The resolved target device connection to control.
    pub target_connection_id: String,
    /// Stable navigation context; absent for fixed OSS grants.
    pub target_device_id: Option<String>,
    pub target_org_id: Option<i32>,
    /// The reusable grant-session token the control end must attach to every
    /// RequestRemoteAccess for this target, including desktop and file-manager sessions.
    pub grant_session_id: String,
    /// The redeemed code's capability ceiling, so the control end can hide the
    /// entries a dimension explicitly denies. This is a UX hint only — the host
    /// still enforces `meet(ceiling, global)` plus live approval, so a control end
    /// that ignores it gains nothing. Always present here (the open-source portable
    /// redeem is always capability-scoped); `Option` for wire parity with the
    /// manager, whose owner redeem returns `None` (unrestricted full control).
    pub access_ceiling: Option<SecuritySettings>,
}

#[utoipa::path(
    tag = TAG,
    summary = "Redeem an access-grant code into a capability-scoped session",
    request_body(content = RedeemCodeParams),
    responses(
        (status = 200, description = "Redeem result", body = RestResponse<RedeemCodeResult>),
    ),
)]
#[post("/api/desk/redeem-code")]
#[allow(clippy::too_many_arguments)] // Actix extractors keep policy and session ownership explicit.
pub async fn redeem_code(
    req: HttpRequest,
    body: web::Json<RedeemCodeParams>,
    settings: web::Data<SharedSettings>,
    connection_map: web::Data<desk_signal::model::SharedConnectionMap>,
    client_ip: web::Data<ClientIpExtractor>,
    rate_limiter: web::Data<Arc<AuthRateLimiter>>,
    session: Session,
    configuration: Option<web::Data<desk_signal::config::ConfigContext>>,
) -> Result<HttpResponse, AWError> {
    let params = body.into_inner();

    // Topology gate — strictly before any code resolution (never leak a target
    // off a topology that must not redeem). Only the portable `Default` mode is a
    // trusted-central unit; every other mode hard-rejects.
    let (is_trusted_central, revision) = {
        let settings = settings.read().await;
        (
            matches!(
                settings.args.startup_mode,
                crate::model::settings::StartupMode::Default
            ),
            settings.user.auth_revision,
        )
    };
    if !is_trusted_central {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "Code redemption is not supported on this deployment".to_string(),
        )));
    }

    let Some(configuration) = configuration else {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::SYSTEM_ERROR,
            "Access-code configuration is unavailable".into(),
        )));
    };
    let policy = configuration.read().await.access_code_protection.policy;

    // Count before parsing or looking up the secret code. Trusted proxy handling
    // and IPv6 prefix aggregation are shared with account login.
    let network = client_ip.network_key(&req);
    if rate_limiter.consume_redeem(network, &policy) == QuotaDecision::Limited {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::TOO_MANY_ATTEMPTS,
            "Too many attempts. Please try again later.".to_string(),
        )));
    }

    let code = params.code.trim().to_string();
    if code.is_empty() {
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::INVALID_PARAMS,
            "Code is empty".to_string(),
        )));
    }

    // An empty authoritative online map cannot contain a redeemable target.
    let online_map_empty = connection_map.read().await.is_empty();
    let resolved = if online_map_empty {
        None
    } else {
        match desk_signal::device_code_store::resolve_online(
            desk_signal::db::get_db(),
            connection_map.get_ref(),
            &code,
        )
        .await
        {
            Ok(value) => value,
            Err(_) => {
                return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                    DeskErrorCode::SYSTEM_ERROR,
                    "Device code lookup is unavailable".into(),
                )));
            }
        }
    };
    let Some((target_connection_id, code_snapshot)) = resolved else {
        if rate_limiter.record_redeem_failure(network, &policy) == QuotaDecision::Limited {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::TOO_MANY_ATTEMPTS,
                "Too many attempts. Please try again later.".into(),
            )));
        }
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::DEVICE_NOT_FOUND,
            "Code not found or device is offline".into(),
        )));
    };
    let target_client_id = code_snapshot.client_id;
    // A concurrent rotation may invalidate this snapshot, but can never promote
    // an old code to the new generation or a different capability ceiling.
    let ceiling = SecuritySettings::parse_code_ceiling(code_snapshot.capabilities.as_deref());
    let generation = code_snapshot.generation as i64;

    // Do not mint a grant while the durable central mirror is locked. Without
    // this check a code holder could redeem after the generation bump and keep
    // that newly minted grant for use immediately after the host unlocks.
    match target_is_remote_access_locked(&target_client_id).await {
        Ok(false) => {}
        Ok(true) => {
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::REMOTE_ACCESS_LOCKED,
                "Remote access is locked by the host".to_string(),
            )));
        }
        Err(error) => {
            log::error!("Failed to read remote-access lock state during redeem: {error}");
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::REMOTE_ACCESS_LOCKED,
                "Remote access lock state is unavailable".to_string(),
            )));
        }
    }

    // Mint a code-session principal + a reusable grant bound to it, then remember
    // the code-session identity in the encrypted cookie. The signaling plane
    // resolves this identity and looks up the grant to stamp the ceiling; the REST
    // plane scopes the session to this target.
    let code_session_id = desk_utils::string::generate_device_code(CODE_SESSION_ID_LEN);
    let record = GrantSessionRecord {
        principal: GrantPrincipal::from_code_session(&code_session_id),
        target_device: target_client_id,
        access_ceiling: Some(ceiling.clone()),
        generation,
    };
    let store = desk_signal::access_grant::global_access_grant_store();
    let minted = match store
        .mint(
            &record,
            desk_signal_facade::grant::DEFAULT_GRANT_SESSION_TTL_SECS,
        )
        .await
    {
        Ok(m) => m,
        Err(e) => {
            log::error!("Failed to mint access grant: {e}");
            return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
                DeskErrorCode::SYSTEM_ERROR,
                "Failed to establish a grant session".to_string(),
            )));
        }
    };

    crate::service::password::begin_session(&session, revision)?;
    let cookie = CodeSessionCookie {
        code_session_id,
        grant_session_id: minted.grant_session_id.clone(),
        target_connection_id: target_connection_id.clone(),
    };
    if let Err(e) = session.insert(CODE_SESSION_KEY, &cookie) {
        log::error!("Failed to persist code-session cookie: {e}");
        return Ok(HttpResponse::Ok().json(RestResponse::<()>::failed(
            DeskErrorCode::SYSTEM_ERROR,
            "Failed to establish a code session".to_string(),
        )));
    }

    log::info!("Access-grant code redeemed for a capability-scoped session");
    Ok(
        HttpResponse::Ok().json(RestResponse::succeed_with_data(RedeemCodeResult {
            target_connection_id,
            target_device_id: None,
            target_org_id: None,
            grant_session_id: minted.grant_session_id,
            access_ceiling: Some(ceiling),
        })),
    )
}

async fn target_is_remote_access_locked(client_id: &str) -> Result<bool, sea_orm::DbErr> {
    target_is_remote_access_locked_in(desk_signal::db::get_db(), client_id).await
}

async fn target_is_remote_access_locked_in<C: sea_orm::ConnectionTrait>(
    db: &C,
    client_id: &str,
) -> Result<bool, sea_orm::DbErr> {
    use sea_orm::EntityTrait as _;
    Ok(
        desk_signal::entity::host_remote_access_state::Entity::find_by_id(client_id)
            .one(db)
            .await?
            .is_some_and(|state| state.locked),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::{Args, Settings, SharedSettings, StartupMode};
    use actix_session::{SessionMiddleware, storage::CookieSessionStore};
    use actix_web::{
        App,
        cookie::Key,
        test::{self, TestRequest},
        web,
    };

    struct TestPersistence;
    #[async_trait::async_trait]
    impl desk_signal::config::ConfigPersistence for TestPersistence {
        async fn persist(
            &self,
            _: &desk_signal::config::GlobalConfig,
        ) -> Result<std::io::Result<()>, sea_orm::DbErr> {
            Ok(Ok(()))
        }
    }
    fn configuration() -> web::Data<desk_signal::config::ConfigContext> {
        let mut config = desk_signal::config::GlobalConfig::default();
        config.metadata.instance = "redeem-test".into();
        web::Data::from(
            desk_signal::config::ConfigContext::new(config, Arc::new(TestPersistence)).unwrap(),
        )
    }

    fn settings_with_mode(mode: StartupMode) -> SharedSettings {
        let mut settings = Settings::default();
        let mut temp_path = std::env::temp_dir();
        temp_path.push(format!("redeem_test_{}.toml", uuid::Uuid::new_v4()));
        settings.args = Args {
            config_file_path: Some(temp_path.clone()),
            startup_mode: mode,
            ..Default::default()
        };
        SharedSettings::from(settings)
    }

    async fn call_redeem(settings: SharedSettings, peer: &str, code: &str) -> serde_json::Value {
        let connection_map = web::Data::new(desk_signal::model::SharedConnectionMap::from(
            std::collections::BTreeMap::new(),
        ));
        let app = test::init_service(
            App::new()
                .app_data(configuration())
                .app_data(web::Data::new(settings))
                .app_data(connection_map)
                .app_data(web::Data::new(ClientIpExtractor::default()))
                .app_data(web::Data::new(Arc::new(AuthRateLimiter::new(64))))
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .service(redeem_code),
        )
        .await;
        let req = TestRequest::post()
            .peer_addr(peer.parse().unwrap())
            .uri("/api/desk/redeem-code")
            .set_json(serde_json::json!({ "code": code }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
        test::read_body_json(resp).await
    }

    /// Redemption is refused before any code resolution on a non-trusted-central
    /// topology, so a target is never leaked off-topology.
    #[actix_web::test]
    async fn topology_gate_rejects_non_default_mode() {
        let body = call_redeem(
            settings_with_mode(StartupMode::Signaling),
            "10.0.0.1:1",
            "ABC123",
        )
        .await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], DeskErrorCode::FEATURE_UNAVAILABLE.code());
    }

    #[actix_web::test]
    async fn empty_code_is_rejected() {
        let body = call_redeem(
            settings_with_mode(StartupMode::Default),
            "10.0.0.2:1",
            "   ",
        )
        .await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], DeskErrorCode::INVALID_PARAMS.code());
    }

    /// An unknown code resolves to no live device — reported uniformly, never as a
    /// distinct "wrong code vs offline" oracle.
    #[actix_web::test]
    async fn unknown_code_is_device_not_found() {
        let body = call_redeem(
            settings_with_mode(StartupMode::Default),
            "10.0.0.3:1",
            "NOPE01",
        )
        .await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], DeskErrorCode::DEVICE_NOT_FOUND.code());
    }

    #[actix_web::test]
    async fn runtime_configuration_changes_limits_without_erasing_history() {
        let configuration = configuration();
        configuration
            .update(|config| {
                config.access_code_protection.policy.network_max_attempts = 1;
                Ok::<_, sea_orm::DbErr>(Some(()))
            })
            .await
            .unwrap();
        let app = test::init_service(
            App::new()
                .app_data(configuration.clone())
                .app_data(web::Data::new(settings_with_mode(StartupMode::Default)))
                .app_data(web::Data::new(
                    desk_signal::model::SharedConnectionMap::new_oss(),
                ))
                .app_data(web::Data::new(ClientIpExtractor::default()))
                .app_data(web::Data::new(Arc::new(AuthRateLimiter::new(64))))
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .service(redeem_code),
        )
        .await;
        for (step, expected) in [
            DeskErrorCode::DEVICE_NOT_FOUND,
            DeskErrorCode::TOO_MANY_ATTEMPTS,
            DeskErrorCode::DEVICE_NOT_FOUND,
            DeskErrorCode::TOO_MANY_ATTEMPTS,
            DeskErrorCode::TOO_MANY_ATTEMPTS,
        ]
        .into_iter()
        .enumerate()
        {
            if step >= 2 {
                configuration
                    .update(|config| {
                        let policy = &mut config.access_code_protection.policy;
                        policy.network_max_attempts = if step == 2 { 2 } else { 100 };
                        if step == 3 {
                            policy.max_failures = 1;
                        }
                        if step == 4 {
                            policy.lock_base_sec = 1;
                            policy.lock_max_sec = 1;
                        }
                        Ok::<_, sea_orm::DbErr>(Some(()))
                    })
                    .await
                    .unwrap();
            }
            let response = test::call_service(
                &app,
                TestRequest::post()
                    .uri("/api/desk/redeem-code")
                    .peer_addr("198.51.100.41:1".parse().unwrap())
                    .set_json(serde_json::json!({"code":"WRONG"}))
                    .to_request(),
            )
            .await;
            let body: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(body["code"], expected.code());
        }
    }

    #[actix_web::test]
    async fn default_mode_without_configuration_refuses_redemption() {
        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(settings_with_mode(StartupMode::Default)))
                .app_data(web::Data::new(
                    desk_signal::model::SharedConnectionMap::new_oss(),
                ))
                .app_data(web::Data::new(ClientIpExtractor::default()))
                .app_data(web::Data::new(Arc::new(AuthRateLimiter::new(64))))
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .service(redeem_code),
        )
        .await;
        let response = test::call_service(
            &app,
            TestRequest::post()
                .uri("/api/desk/redeem-code")
                .set_json(serde_json::json!({"code":"WRONG"}))
                .to_request(),
        )
        .await;
        assert!(response.status().is_success());
        let body: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(body["code"], DeskErrorCode::SYSTEM_ERROR.code());
    }

    #[actix_web::test]
    async fn failed_redemption_locks_the_network_before_the_next_lookup() {
        use crate::service::rate_limit::LOGIN_MAX_FAILURES;
        let extractor = ClientIpExtractor::default();
        let network = extractor.key_for("2001:db8:1:2::1".parse().unwrap());
        let limiter = Arc::new(AuthRateLimiter::new(64));
        for _ in 0..LOGIN_MAX_FAILURES - 1 {
            assert_eq!(
                limiter.record_redeem_failure(network, &desk_signal_facade::access_code_protection::AccessCodeProtectionPolicy::default()),
                QuotaDecision::Allowed
            );
        }
        let app = test::init_service(
            App::new()
                .app_data(configuration())
                .app_data(web::Data::new(settings_with_mode(StartupMode::Default)))
                .app_data(web::Data::new(
                    desk_signal::model::SharedConnectionMap::new_oss(),
                ))
                .app_data(web::Data::new(extractor))
                .app_data(web::Data::new(limiter.clone()))
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .service(redeem_code),
        )
        .await;
        for (peer, code, expected) in [
            (
                "[2001:db8:1:2::1]:1",
                "WRONG",
                DeskErrorCode::TOO_MANY_ATTEMPTS,
            ),
            // A different address in the prefix and a forged XFF cannot evade the lock.
            (
                "[2001:db8:1:2::abcd]:1",
                "",
                DeskErrorCode::TOO_MANY_ATTEMPTS,
            ),
            ("[2001:db8:1:3::1]:1", "", DeskErrorCode::INVALID_PARAMS),
        ] {
            let response = test::call_service(
                &app,
                TestRequest::post()
                    .uri("/api/desk/redeem-code")
                    .peer_addr(peer.parse().unwrap())
                    .insert_header(("x-forwarded-for", "198.51.100.9"))
                    .set_json(serde_json::json!({"code": code}))
                    .to_request(),
            )
            .await;
            assert!(response.status().is_success());
            let body: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(body["code"], expected.code());
        }
        assert_eq!(limiter.login_lock_ttl(&network), None);
    }

    /// The success result carries the code's ceiling under `access_ceiling`, the
    /// wire field the control end reads to hide capability-denied entries. Guards the
    /// field name / presence the frontend contract depends on (a full mint path needs
    /// a live connection + global DB, out of reach for a unit test).
    #[test]
    fn result_serializes_access_ceiling() {
        let ceiling = SecuritySettings {
            allow_terminal: Some(true),
            allow_file_transfer: Some(false),
            ..SecuritySettings::all_prompt()
        };
        let result = RedeemCodeResult {
            target_connection_id: "conn-1".to_string(),
            target_device_id: None,
            target_org_id: None,
            grant_session_id: "gs-1".to_string(),
            access_ceiling: Some(ceiling),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["access_ceiling"]["allow_terminal"], true);
        assert_eq!(json["access_ceiling"]["allow_file_transfer"], false);
        assert_eq!(
            json["access_ceiling"]["allow_clipboard_sync"],
            serde_json::Value::Null
        );
    }

    #[actix_web::test]
    async fn redeem_lock_lookup_reads_the_durable_oss_mirror() {
        use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, Database, Schema, Set};

        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(
            &schema.create_table_from_entity(desk_signal::entity::host_remote_access_state::Entity),
        )
        .await
        .unwrap();
        desk_signal::entity::host_remote_access_state::ActiveModel {
            client_id: Set("host-locked".into()),
            locked: Set(true),
            state_version: Set(4),
            lock_id: Set(Some("lock-a".into())),
            updated_at: Set(desk_agent_data_store::datetime::utc_now()),
        }
        .insert(&db)
        .await
        .unwrap();

        assert!(
            target_is_remote_access_locked_in(&db, "host-locked")
                .await
                .unwrap()
        );
        assert!(
            !target_is_remote_access_locked_in(&db, "host-unseen")
                .await
                .unwrap()
        );
    }
}
