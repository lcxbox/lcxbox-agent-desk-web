//! Local tuning fields. The same declarations drive PATCH, projections and catalog origins.
use super::settings::{applicable, has_host};
use crate::daemon::{
    pc_manager::{
        DEFAULT_DAEMON_ICE_DISCONNECTED_TIMEOUT_SECS, DEFAULT_DAEMON_ICE_FAILED_TIMEOUT_SECS,
    },
    worker_manager::DEFAULT_WORKER_HEARTBEAT_TIMEOUT_SECS,
};
use crate::{
    error::{DeskError, DeskErrorCode},
    model::{
        settings::{
            DEFAULT_ADAPTIVE_THROTTLE_MS, DEFAULT_UI_READBACK, MAX_UI_READBACK_BUDGET_MS,
            MAX_UI_READBACK_DELAY_MS, MAX_UI_READBACK_RETRIES, MIN_UI_READBACK_DELAY_MS, Settings,
            SharedSettings, StartupMode,
        },
        settings_coordinator::SettingsCoordinator,
    },
};
use actix_web::{HttpResponse, get, patch, web};
use desk_agent_protocol::computer_use::{
    MAX_ANCESTOR_DEPTH, MAX_ANCESTOR_LABELS, MAX_CONTEXT_ANCESTORS,
};
use desk_ipc_protocol::message::UiAncestorTuning;
use desk_signal_facade::model::virtual_display::{
    DEFAULT_ADAPTIVE_DEBOUNCE_MS, DEFAULT_ADAPTIVE_MIN_DELTA_PX,
};
use desk_utils::{rest::RestResponse, settings_catalog::SettingOrigin};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

const SEMANTIC_UI: bool = cfg!(any(windows, target_os = "macos", target_os = "linux"));
const MAX_SAFE: u64 = 9_007_199_254_740_991;

#[derive(Serialize, ToSchema)]
pub struct FlagValue<T> {
    #[serde(rename = "override")]
    pub configured: Option<T>,
    pub default: Option<T>,
    pub invalid: bool,
}
fn daemon(m: &StartupMode) -> bool {
    *m == StartupMode::ServiceDaemon
}
fn any_host(m: &StartupMode) -> bool {
    *m != StartupMode::SessionWorker
}
fn av1() -> bool {
    static AVAILABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        desk_capture_engine::video_encoder::video_encoder_factory::list_video_encoder()
            .iter()
            .any(|v| v == "AV1")
    });
    *AVAILABLE
}

macro_rules! valid_flag {
    (opus_encoder_application, $v:expr, $range:pat) => {
        matches!($v.as_str(), "Audio" | "Voip" | "LowDelay")
    };
    (agent_session_upload_dir, $v:expr, $range:pat) => {
        crate::worker::file_transfer_dispatcher::session_directory::validate_custom_root($v).is_ok()
    };
    ($name:ident, $v:expr, $range:pat) => {
        matches!(*$v, $range)
    };
}

macro_rules! flags {
    ($($key:ident: $ty:ty, $role:ident, $available:expr, $default:expr, $valid:pat, $($path:ident).+;)+) => {
        #[derive(Serialize, ToSchema)]
        pub struct HostFlags {
            $(
                #[serde(skip_serializing_if = "Option::is_none")]
                pub $key: Option<FlagValue<$ty>>,
            )+
        }

        #[derive(Default, Serialize, Deserialize, ToSchema)]
        #[serde(deny_unknown_fields)]
        pub struct HostFlagsPatch {
            $(
                #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "desk_utils::patch::nullable")]
                #[schema(value_type = Option<$ty>, required = false)]
                pub $key: Option<Option<$ty>>,
            )+
        }

        pub(crate) fn flag_origins(s: &Settings) -> Vec<(&'static str, SettingOrigin)> {
            let mut entries = Vec::new();
            $(
                if $available {
                    let origin = match &s.$($path).+ {
                        None => SettingOrigin::Default,
                        Some(v) if valid_flag!($key, v, $valid) => SettingOrigin::Overridden,
                        Some(_) => SettingOrigin::Invalid,
                    };
                    entries.push((stringify!($key), origin));
                }
            )+
            entries
        }

        impl HostFlags {
            fn read(s: &Settings) -> Self {
                Self {
                    $(
                        $key: ($available && $role(&s.args.startup_mode)).then(|| {
                            let configured = s.$($path).+.to_owned();
                            let invalid = configured.as_ref().is_some_and(|v| !valid_flag!($key, v, $valid));
                            FlagValue {
                                configured: if invalid { None } else { configured },
                                default: $default,
                                invalid,
                            }
                        }),
                    )+
                }
            }
        }

        impl HostFlagsPatch {
            fn apply(self, s: &mut Settings) -> Result<(), DeskError> {
                let check_timeout = self.worker_heartbeat_timeout_secs.is_some()
                    || (self.worker_heartbeat_watchdog_enabled.is_some()
                        && s.system.worker_heartbeat_watchdog_enabled == Some(false));
                $(
                    if let Some(change) = self.$key {
                        applicable($available && $role(&s.args.startup_mode))?;
                        if change.as_ref().is_some_and(|v| !valid_flag!($key, v, $valid)) {
                            return DeskError::custom_error(DeskErrorCode::INVALID_PARAMS, stringify!($key));
                        }
                        s.$($path).+ = change;
                    }
                )+
                if check_timeout && s.system.worker_heartbeat_watchdog_enabled != Some(false)
                    && s.system.worker_heartbeat_timeout_secs.is_some_and(|v| !(6..=MAX_SAFE).contains(&v))
                {
                    return DeskError::custom_error(DeskErrorCode::INVALID_PARAMS, "Invalid watchdog timeout");
                }
                Ok(())
            }
        }
    }
}
flags! {
    max_ancestor_depth: u32, has_host, SEMANTIC_UI, Some(UiAncestorTuning::default().max_ancestor_depth), 0..=MAX_ANCESTOR_DEPTH, system.max_ancestor_depth;
    max_ancestor_labels: u32, has_host, SEMANTIC_UI, Some(UiAncestorTuning::default().max_ancestor_labels), 0..=MAX_ANCESTOR_LABELS, system.max_ancestor_labels;
    max_context_ancestors: u32, has_host, SEMANTIC_UI, Some(UiAncestorTuning::default().max_context_ancestors), 0..=MAX_CONTEXT_ANCESTORS, system.max_context_ancestors;
    ui_readback_initial_delay_ms: u32, has_host, SEMANTIC_UI, Some(DEFAULT_UI_READBACK.initial_delay_ms), MIN_UI_READBACK_DELAY_MS..=MAX_UI_READBACK_DELAY_MS, system.ui_readback_initial_delay_ms;
    ui_readback_retries: u32, has_host, SEMANTIC_UI, Some(DEFAULT_UI_READBACK.retries), 0..=MAX_UI_READBACK_RETRIES, system.ui_readback_retries;
    ui_readback_batch_budget_ms: u32, has_host, SEMANTIC_UI, Some(DEFAULT_UI_READBACK.batch_budget_ms), 0..=MAX_UI_READBACK_BUDGET_MS, system.ui_readback_batch_budget_ms;
    webrtc_ice_disconnected_timeout_secs: u64, has_host, true, Some(DEFAULT_DAEMON_ICE_DISCONNECTED_TIMEOUT_SECS), 1..=MAX_SAFE, system.webrtc_ice_disconnected_timeout_secs;
    webrtc_ice_failed_timeout_secs: u64, has_host, true, Some(DEFAULT_DAEMON_ICE_FAILED_TIMEOUT_SECS), 1..=MAX_SAFE, system.webrtc_ice_failed_timeout_secs;
    worker_heartbeat_watchdog_enabled: bool, daemon, true, Some(true), _, system.worker_heartbeat_watchdog_enabled;
    worker_heartbeat_timeout_secs: u64, daemon, true, Some(DEFAULT_WORKER_HEARTBEAT_TIMEOUT_SECS), 6..=MAX_SAFE, system.worker_heartbeat_timeout_secs;
    adaptive_debounce_ms: u64, has_host, cfg!(any(windows, target_os="macos")), Some(DEFAULT_ADAPTIVE_DEBOUNCE_MS), 100..=3_600_000, virtual_display.adaptive_debounce_ms;
    adaptive_throttle_ms: u64, daemon, cfg!(windows), Some(DEFAULT_ADAPTIVE_THROTTLE_MS), 0..=60_000, virtual_display.adaptive_throttle_ms;
    adaptive_min_delta_px: u32, has_host, cfg!(any(windows, target_os="macos")), Some(DEFAULT_ADAPTIVE_MIN_DELTA_PX), 1..=1024, virtual_display.adaptive_min_delta_px;
    tokio_console_enabled: bool, any_host, cfg!(tokio_unstable), Some(false), _, log.tokio_console_enabled;
    enable_d3d_debug: bool, has_host, cfg!(windows), Some(false), _, enable_d3d_debug;
    x264_encoder_quality: u32, has_host, true, None, 1..=51, encoder_overrides.x264_encoder.quality;
    x264_encoder_gop: u32, has_host, true, Some(0), _, encoder_overrides.x264_encoder.gop;
    h264_encoder_bps: u32, has_host, true, None, 1.., encoder_overrides.h264_encoder.bps;
    h264_encoder_gop: u32, has_host, true, Some(120), _, encoder_overrides.h264_encoder.gop;
    vp8_encoder_bps: u32, has_host, true, Some(50_000_000), 1000.., encoder_overrides.vp8_encoder.bps;
    vp8_encoder_quality: u32, has_host, true, None, 0..=63, encoder_overrides.vp8_encoder.quality;
    vp9_encoder_bps: u32, has_host, true, Some(50_000_000), 1000.., encoder_overrides.vp9_encoder.bps;
    vp9_encoder_quality: u32, has_host, true, None, 0..=63, encoder_overrides.vp9_encoder.quality;
    av1_encoder_crf: u32, has_host, av1(), None, 0..=63, encoder_overrides.av1_encoder.crf;
    av1_encoder_preset: u32, has_host, av1(), Some(12), 0..=13, encoder_overrides.av1_encoder.preset;
    av1_encoder_rtc: bool, has_host, av1(), Some(true), _, encoder_overrides.av1_encoder.rtc;
    av1_encoder_target_bps: u32, has_host, av1(), Some(0), _, encoder_overrides.av1_encoder.target_bps;
    opus_encoder_application: String, has_host, true, Some("Audio".into()), _, encoder_overrides.opus_encoder.application;
    agent_session_upload_dir: String, has_host, true, None, _, system.agent_session_upload_dir;
}
#[utoipa::path(tag="Settings",responses((status=200,body=RestResponse<HostFlags>)))]
#[get("/settings/flags")]
pub async fn query_host_flags(settings: web::Data<SharedSettings>) -> HttpResponse {
    HttpResponse::Ok().json(RestResponse::succeed_with_data(HostFlags::read(
        &*settings.read().await,
    )))
}
#[utoipa::path(tag="Settings",request_body=HostFlagsPatch,responses((status=200,body=RestResponse<HostFlags>)))]
#[patch("/settings/flags")]
pub async fn update_host_flags(
    p: web::Json<HostFlagsPatch>,
    coordinator: web::Data<SettingsCoordinator>,
) -> Result<HttpResponse, DeskError> {
    let p = p.into_inner();
    let (_, view) = coordinator
        .commit_and_read(move |s| p.apply(s), HostFlags::read)
        .await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(view)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[actix_web::test]
    async fn ui_readback_flags_require_owner_and_commit_atomically_without_policy_changes() {
        use actix_session::{Session, SessionMiddleware, storage::CookieSessionStore};
        use actix_web::{App, cookie::Key, middleware::from_fn, test};
        use desk_server_user::{model::CurrentUser, service::UserSessionAccessor};
        use serde_json::Value;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings::for_test_config(&dir.path().join("config.toml"));
        settings.args.startup_mode = StartupMode::DeskServer;
        let shared = Arc::new(SharedSettings::from(settings));
        let coordinator = SettingsCoordinator::from_settings(shared.clone()).await;
        let app = test::init_service(
            App::new()
                .wrap(SessionMiddleware::new(
                    CookieSessionStore::default(),
                    Key::generate(),
                ))
                .app_data(web::Data::from(shared.clone()))
                .app_data(web::Data::new(coordinator))
                .route(
                    "/login",
                    web::post().to(|session: Session| async move {
                        session
                            .set_current_user(&CurrentUser::new_admin("owner"))
                            .unwrap();
                        HttpResponse::Ok().finish()
                    }),
                )
                .service(
                    web::scope("/api/desk")
                        .wrap(from_fn(crate::controller::user::enforce_device_scope))
                        .service(query_host_flags)
                        .service(update_host_flags)
                        .service(crate::controller::settings::update_settings),
                ),
        )
        .await;
        let path = "/api/desk/settings/flags";
        let anonymous = test::try_call_service(
            &app,
            test::TestRequest::patch()
                .uri(path)
                .set_json(json!({"ui_readback_retries":0}))
                .to_request(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            anonymous.error_response().status(),
            actix_web::http::StatusCode::UNAUTHORIZED
        );
        let login =
            test::call_service(&app, test::TestRequest::post().uri("/login").to_request()).await;
        let cookie = login.response().cookies().next().unwrap().into_owned();
        let response: Value = test::call_and_read_body_json(
            &app,
            test::TestRequest::get()
                .uri(path)
                .cookie(cookie.clone())
                .to_request(),
        )
        .await;
        let defaults = &response["data"];
        assert_eq!(defaults["max_ancestor_depth"]["default"], 16);
        assert_eq!(defaults["max_ancestor_labels"]["default"], 4);
        assert_eq!(defaults["max_context_ancestors"]["default"], 2);
        assert_eq!(defaults["ui_readback_initial_delay_ms"]["default"], 50);
        assert_eq!(defaults["ui_readback_retries"]["default"], 3);
        assert_eq!(defaults["ui_readback_batch_budget_ms"]["default"], 1000);

        let patch = |uri: &str, body: Value| {
            test::TestRequest::patch()
                .uri(uri)
                .cookie(cookie.clone())
                .set_json(body)
                .to_request()
        };
        for (uri, body) in [
            (
                path,
                json!({"ui_readback_initial_delay_ms": 10, "ui_readback_batch_budget_ms": 0}),
            ),
            (path, json!({"ui_readback_retries": 0})),
            (
                path,
                json!({"max_ancestor_depth":32,"max_ancestor_labels":0,"max_context_ancestors":3}),
            ),
            ("/api/desk/settings", json!({"port": 8889})),
        ] {
            let response: Value = test::call_and_read_body_json(&app, patch(uri, body)).await;
            assert_eq!(response["success"], true);
        }
        for invalid in [
            json!({"max_ancestor_depth":33}),
            json!({"max_ancestor_depth":1,"max_ancestor_labels":9}),
            json!({"max_ancestor_labels":8,"max_context_ancestors":4}),
            json!({"ui_readback_initial_delay_ms": 9}),
            json!({"ui_readback_initial_delay_ms": 201}),
            json!({"ui_readback_initial_delay_ms": 200, "ui_readback_retries": 5}),
            json!({"ui_readback_retries": 4, "ui_readback_batch_budget_ms": 3001}),
        ] {
            let response: Value = test::call_and_read_body_json(&app, patch(path, invalid)).await;
            assert_eq!(response["success"], false);
            assert_eq!(response["code"], DeskErrorCode::INVALID_PARAMS.code());
        }
        let live = shared.read().await.clone();
        assert_eq!(live.computer_use.revision, 0);
        let saved = Settings::load_readonly_from_store(&live.args, live.store().clone()).unwrap();
        for s in [&live, &saved] {
            assert_eq!(s.system.port, 8889);
            assert_eq!(
                s.system.ui_ancestors(),
                UiAncestorTuning {
                    max_ancestor_depth: 32,
                    max_ancestor_labels: 0,
                    max_context_ancestors: 3
                }
            );
            assert_eq!(s.system.ui_readback_initial_delay_ms, Some(10));
            assert_eq!(s.system.ui_readback_retries, Some(0));
            assert_eq!(s.system.ui_readback_batch_budget_ms, Some(0));
        }
        let response: Value = test::call_and_read_body_json(
            &app,
            patch(
                path,
                json!({"ui_readback_retries":null,"max_ancestor_depth":null}),
            ),
        )
        .await;
        assert_eq!(
            response["data"]["ui_readback_retries"]["override"],
            Value::Null
        );
        assert_eq!(
            response["data"]["ui_readback_batch_budget_ms"]["override"],
            0
        );
        let reloaded =
            Settings::load_readonly_from_store(&live.args, live.store().clone()).unwrap();
        assert_eq!(reloaded.system.max_ancestor_depth, None);
        assert_eq!(reloaded.system.ui_ancestors().max_ancestor_depth, 16);
        assert_eq!(reloaded.system.ui_ancestors().max_ancestor_labels, 0);
        assert_eq!(reloaded.system.ui_readback_retries, None);
        assert_eq!(reloaded.system.ui_readback().retries, 3);
    }

    #[test]
    fn ui_readback_disk_values_and_startup_modes() {
        let mut s = Settings::default();
        s.system = toml::from_str("ui_readback_initial_delay_ms = 201\nui_readback_retries = 5\nui_readback_batch_budget_ms = 3001\nmax_ancestor_depth = 33\nmax_ancestor_labels = 9\nmax_context_ancestors = 4").unwrap();
        assert_eq!(s.system.ui_ancestors(), UiAncestorTuning::default());
        assert_eq!(s.system.ui_readback(), DEFAULT_UI_READBACK);
        for mode in [
            StartupMode::Default,
            StartupMode::DeskServer,
            StartupMode::ServiceDaemon,
        ] {
            s.args.startup_mode = mode;
            let flags = HostFlags::read(&s);
            assert!(flags.max_ancestor_depth.unwrap().invalid);
            assert!(flags.max_ancestor_labels.unwrap().invalid);
            assert!(flags.max_context_ancestors.unwrap().invalid);
            assert!(flags.ui_readback_initial_delay_ms.unwrap().invalid);
            assert!(flags.ui_readback_retries.unwrap().invalid);
            assert!(flags.ui_readback_batch_budget_ms.unwrap().invalid);
        }
        let patch = || {
            from_value::<HostFlagsPatch>(json!({"ui_readback_initial_delay_ms": 200,
            "ui_readback_retries": 4, "ui_readback_batch_budget_ms": 3000}))
            .unwrap()
        };
        patch().apply(&mut s).unwrap();
        let tuning = s.system.ui_readback();
        assert_eq!(tuning.initial_delay_ms, 200);
        assert_eq!(tuning.retries, 4);
        assert_eq!(tuning.batch_budget_ms, 3000);
        for mode in [StartupMode::Signaling, StartupMode::SessionWorker] {
            s.args.startup_mode = mode;
            assert!(HostFlags::read(&s).ui_readback_retries.is_none());
            assert!(patch().apply(&mut s).is_err());
        }
        for invalid in [json!(-1), json!(1.5), json!("0")] {
            assert!(from_value::<HostFlagsPatch>(json!({"ui_readback_retries":invalid})).is_err());
        }
    }

    #[test]
    fn watchdog_combined_repair_and_sparse_overrides_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("flags-{}.toml", uuid::Uuid::new_v4()));
        let mut s = Settings::for_test_config(&tmp);
        s.args.startup_mode = StartupMode::ServiceDaemon;
        s.system.worker_heartbeat_watchdog_enabled = Some(false);
        s.system.worker_heartbeat_timeout_secs = Some(0);
        let view = HostFlags::read(&s);
        assert!(view.worker_heartbeat_timeout_secs.unwrap().invalid);
        let patch = |body| from_value::<HostFlagsPatch>(body).unwrap();
        assert!(
            patch(json!({"worker_heartbeat_watchdog_enabled":null}))
                .apply(&mut s.clone())
                .is_err()
        );
        patch(json!({"h264_encoder_gop":60})).apply(&mut s).unwrap();
        assert_eq!(s.system.worker_heartbeat_timeout_secs, Some(0));
        patch(json!({"worker_heartbeat_watchdog_enabled":null,"worker_heartbeat_timeout_secs":6}))
            .apply(&mut s)
            .unwrap();
        s.save().unwrap();
        let mut reloaded = Settings::load_readonly_from_store(&s.args, s.store().clone()).unwrap();
        assert_eq!(reloaded.system.worker_heartbeat_watchdog_enabled, None);
        assert_eq!(reloaded.system.worker_heartbeat_timeout_secs, Some(6));
        assert_eq!(reloaded.encoder_overrides.h264_encoder.gop, Some(60));
        assert_eq!(reloaded.encoder_overrides.h264_encoder.bps, None);
        patch(json!({"worker_heartbeat_timeout_secs":null,"h264_encoder_gop":null}))
            .apply(&mut reloaded)
            .unwrap();
        reloaded.save().unwrap();
        let text = std::fs::read_to_string(&tmp).unwrap();
        assert!(!text.contains("worker_heartbeat_timeout_secs"));
        assert!(!text.contains("[encoder_overrides"));
        std::fs::remove_file(tmp).unwrap();
    }

    #[test]
    fn host_flags_enforce_role_and_exact_integer_ranges() {
        let mut s = Settings::default();
        let patch = |body| from_value::<HostFlagsPatch>(body).unwrap();
        assert!(
            patch(json!({"worker_heartbeat_watchdog_enabled":false}))
                .apply(&mut s)
                .is_err()
        );
        for value in [0, MAX_SAFE + 1] {
            assert!(
                patch(json!({"webrtc_ice_failed_timeout_secs":value}))
                    .apply(&mut s)
                    .is_err()
            );
        }
        patch(json!({"webrtc_ice_failed_timeout_secs":1}))
            .apply(&mut s)
            .unwrap();
        assert_eq!(
            HostFlags::read(&s)
                .webrtc_ice_failed_timeout_secs
                .unwrap()
                .configured,
            Some(1)
        );
        s.args.startup_mode = StartupMode::Signaling;
        assert!(HostFlags::read(&s).webrtc_ice_failed_timeout_secs.is_none());
        assert!(
            patch(json!({"webrtc_ice_failed_timeout_secs":null}))
                .apply(&mut s)
                .is_err()
        );
        s.args.startup_mode = StartupMode::DeskServer;
        patch(json!({"webrtc_ice_failed_timeout_secs":null}))
            .apply(&mut s)
            .unwrap();
        let timeout = HostFlags::read(&s).webrtc_ice_failed_timeout_secs.unwrap();
        assert_eq!(
            timeout.default,
            Some(DEFAULT_DAEMON_ICE_FAILED_TIMEOUT_SECS)
        );
        assert_eq!(timeout.configured, None);
    }

    #[test]
    fn agent_session_upload_dir_validates_resets_and_marks_invalid_disk_values() {
        let tmp = tempfile::tempdir().unwrap();
        let valid_dir = tmp
            .path()
            .join("agent-uploads")
            .to_string_lossy()
            .into_owned();
        let mut s = Settings::default();
        s.args.startup_mode = StartupMode::DeskServer;
        let patch = |body| from_value::<HostFlagsPatch>(body).unwrap();

        assert_eq!(
            HostFlags::read(&s)
                .agent_session_upload_dir
                .unwrap()
                .default,
            None
        );
        assert!(
            !HostFlags::read(&s)
                .agent_session_upload_dir
                .unwrap()
                .invalid
        );

        patch(json!({"agent_session_upload_dir": valid_dir}))
            .apply(&mut s)
            .unwrap();
        assert_eq!(
            HostFlags::read(&s)
                .agent_session_upload_dir
                .unwrap()
                .configured
                .as_deref(),
            Some(valid_dir.as_str())
        );

        for bad in ["", "relative/dir", "/", "/tmp/../escape", "/tmp/bad\0dir"] {
            let err = patch(json!({"agent_session_upload_dir": bad}))
                .apply(&mut s)
                .unwrap_err();
            assert!(matches!(
                err,
                DeskError::CustomError(inner) if inner.error_code == DeskErrorCode::INVALID_PARAMS
            ));
        }

        patch(json!({"agent_session_upload_dir": null}))
            .apply(&mut s)
            .unwrap();
        assert_eq!(s.system.agent_session_upload_dir, None);

        s.system.agent_session_upload_dir = Some("relative/from-disk".into());
        let flag = HostFlags::read(&s).agent_session_upload_dir.unwrap();
        assert!(flag.invalid);
        assert_eq!(flag.configured, None);
    }
}
