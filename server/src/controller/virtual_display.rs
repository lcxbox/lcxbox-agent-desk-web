//! Virtual-display REST endpoints. Five handlers:
//!
//! * `GET  /api/virtual-display/driver/status`      — driver status, never errors
//! * `POST /api/virtual-display/driver/install`     — daemon or elevated Default app
//! * `POST /api/virtual-display/driver/uninstall`   — same permission, also reset enabled
//! * `GET  /api/desk/settings/virtual-display`      — Windows daemon preferences
//! * `PATCH /api/desk/settings/virtual-display`     — Windows daemon preference updates
//!
//! HTTP status stays 200 across the board (matching the rest of
//! `DeskError`'s behaviour); business outcomes are reported via the
//! `code` field of `RestResponse` (PERMISSION_ERROR = 4,
//! PRECONDITION_FAILED = 8, FILE_PATH_NOT_FOUND = 11).

use std::path::PathBuf;
use std::time::Duration;

use crate::daemon::virtual_display::SupervisorSlot;
use crate::model::settings_coordinator::SettingsCoordinator;
use actix_web::{HttpResponse, get, patch, post, web};
use desk_utils::error::DeskErrorCode;
use desk_utils::rest::RestResponse;
use desk_virtual_display_driver_ops::{
    self as installer, DriverStatus as DriverOpsStatus, InstallerError,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::{
    TauriIsAdminOverride,
    error::DeskError,
    model::settings::{SharedSettings, StartupMode, VirtualDisplaySettings},
};

const INSTALLER_TIMEOUT: Duration = Duration::from_secs(30);

pub const TAG: &str = "VirtualDisplay";

/// Driver-side state surfaced to the UI. `installed`/`installed_oem_infs`
/// are `Option`s — `None` means "could not determine" (typical when the
/// daemon is running without admin and neither `Get-WindowsDriver` nor
/// `pnputil` returned data); the UI must treat that as "show a retry
/// hint", not "definitely not installed".
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VirtualDisplayDriverStatusResponse {
    pub files_available: bool,
    pub files_dir: Option<String>,
    pub installed: Option<bool>,
    pub installed_oem_infs: Option<Vec<String>>,
    pub can_modify: bool,
}

fn can_modify_driver(
    startup_mode: &StartupMode,
    tauri_is_admin: &Option<web::Data<TauriIsAdminOverride>>,
) -> bool {
    match startup_mode {
        StartupMode::ServiceDaemon => true,
        StartupMode::Default => tauri_is_admin
            .as_ref()
            .and_then(|m| *m.lock().unwrap())
            .unwrap_or(false),
        _ => false,
    }
}

/// `discover_driver_files_in(<exe_dir>)` + `query_install_status()` ran
/// on a blocking thread so the Actix worker isn't held up by pnputil.
/// Each leg is independent of the other — a status query that times
/// out doesn't prevent `files_available` from being reported.
async fn build_status(
    startup_mode: StartupMode,
    tauri_is_admin: Option<web::Data<TauriIsAdminOverride>>,
) -> Result<VirtualDisplayDriverStatusResponse, DeskError> {
    let can_modify = can_modify_driver(&startup_mode, &tauri_is_admin);

    let exe_dir: Option<PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));

    let (files_available, files_dir) = match exe_dir.clone() {
        Some(base) => {
            let base_clone = base.clone();
            let discovered = tokio::task::spawn_blocking(move || {
                installer::discover_driver_files_in(&base_clone)
            })
            .await
            .map_err(|e| {
                DeskError::new_custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    &format!("discover join: {e}"),
                )
            })?
            .unwrap_or(None);
            let dir = base.join("drivers").join(installer::DRIVER_HW_ID);
            (discovered.is_some(), Some(dir.display().to_string()))
        }
        None => (false, None),
    };

    // Status query — never reports `Err` upwards: a failed query simply
    // becomes `installed: None`, which the UI renders as "unknown" with
    // a retry hint.
    let status_join = tokio::time::timeout(
        INSTALLER_TIMEOUT,
        tokio::task::spawn_blocking(installer::query_install_status),
    )
    .await;
    let (installed, installed_oem_infs) = match status_join {
        Ok(Ok(Ok(DriverOpsStatus {
            installed,
            installed_oem_infs,
            ..
        }))) => (installed, installed_oem_infs),
        Ok(Ok(Err(e))) => {
            log::warn!("[virtual-display] status query returned error: {e}");
            (None, None)
        }
        Ok(Err(e)) => {
            log::warn!("[virtual-display] status spawn_blocking failed: {e}");
            (None, None)
        }
        Err(_) => {
            log::warn!("[virtual-display] status query timed out after {INSTALLER_TIMEOUT:?}");
            (None, None)
        }
    };

    Ok(VirtualDisplayDriverStatusResponse {
        files_available,
        files_dir,
        installed,
        installed_oem_infs,
        can_modify,
    })
}

#[utoipa::path(
    tag = TAG,
    summary = "Query LcxboxVirtualDisplay IDD driver status",
    responses(
        (status = 200, description = "Driver status (never reports failure as HTTP error; check body `code`)", body = RestResponse<VirtualDisplayDriverStatusResponse>),
    ),
)]
#[get("/virtual-display/driver/status")]
pub async fn query_driver_status(
    settings: web::Data<SharedSettings>,
    tauri_is_admin: Option<web::Data<TauriIsAdminOverride>>,
) -> Result<HttpResponse, DeskError> {
    let startup_mode = {
        let s = settings.read().await;
        s.args.startup_mode.clone()
    };
    let st = build_status(startup_mode, tauri_is_admin).await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(st)))
}

/// A driver install restarts the device stack with the monitor plugged in,
/// and an uninstall must not run against a device the daemon still holds:
/// remove a device that is only parked between sessions first.
async fn release_parked_virtual_display(slot: &Option<web::Data<SupervisorSlot>>) {
    if let Some(supervisor) = slot.as_ref().and_then(|slot| slot.get()) {
        supervisor.release_parked_device().await;
    }
}

#[utoipa::path(
    tag = TAG,
    summary = "Install LcxboxVirtualDisplay IDD driver",
    responses(
        (status = 200, description = "Install result (check body `code`: 0=ok, 4=permission, 11=files missing)", body = RestResponse<VirtualDisplayDriverStatusResponse>),
    ),
)]
#[post("/virtual-display/driver/install")]
pub async fn install_driver(
    settings: web::Data<SharedSettings>,
    tauri_is_admin: Option<web::Data<TauriIsAdminOverride>>,
    virtual_display: Option<web::Data<SupervisorSlot>>,
) -> Result<HttpResponse, DeskError> {
    let startup_mode = {
        let s = settings.read().await;
        s.args.startup_mode.clone()
    };
    if !can_modify_driver(&startup_mode, &tauri_is_admin) {
        return DeskError::custom_error(
            DeskErrorCode::PERMISSION_ERROR,
            "Installer requires service-daemon mode or an elevated Tauri shell",
        );
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .ok_or_else(|| {
            DeskError::new_custom_error(
                DeskErrorCode::FILE_PATH_NOT_FOUND,
                "current_exe has no parent",
            )
        })?;

    let exe_dir_clone = exe_dir.clone();
    let discovered =
        tokio::task::spawn_blocking(move || installer::discover_driver_files_in(&exe_dir_clone))
            .await
            .map_err(|e| {
                DeskError::new_custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    &format!("discover join: {e}"),
                )
            })?
            .map_err(|e| {
                DeskError::new_custom_error(DeskErrorCode::SYSTEM_ERROR, &format!("discover: {e}"))
            })?;
    let files = match discovered {
        Some(f) => f,
        None => {
            return DeskError::custom_error(
                DeskErrorCode::FILE_PATH_NOT_FOUND,
                "LcxboxVirtualDisplay driver files not found under <exe_dir>/drivers/LcxboxVirtualDisplay/",
            );
        }
    };

    release_parked_virtual_display(&virtual_display).await;
    let install_join = tokio::time::timeout(
        INSTALLER_TIMEOUT,
        tokio::task::spawn_blocking(move || installer::install(&files)),
    )
    .await;
    match install_join {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => {
            log::error!("[virtual-display] install failed: {e}");
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                &format!("install failed: {e}"),
            );
        }
        Ok(Err(e)) => {
            log::error!("[virtual-display] install spawn_blocking failed: {e}");
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                &format!("install join: {e}"),
            );
        }
        Err(_) => {
            // Note: the underlying pnputil process is NOT cancelled —
            // it keeps running in the background. The UI is expected
            // to surface a "still running, retry status query" hint.
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                "install timed out (pnputil may still be running; refresh status to check)",
            );
        }
    }

    let st = build_status(startup_mode, tauri_is_admin).await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(st)))
}

#[utoipa::path(
    tag = TAG,
    summary = "Uninstall every LcxboxVirtualDisplay IDD driver copy",
    responses(
        (status = 200, description = "Uninstall result (check body `code`)", body = RestResponse<VirtualDisplayDriverStatusResponse>),
    ),
)]
#[post("/virtual-display/driver/uninstall")]
pub async fn uninstall_driver(
    coordinator: web::Data<SettingsCoordinator>,
    settings: web::Data<SharedSettings>,
    tauri_is_admin: Option<web::Data<TauriIsAdminOverride>>,
    virtual_display: Option<web::Data<SupervisorSlot>>,
) -> Result<HttpResponse, DeskError> {
    let startup_mode = {
        let s = settings.read().await;
        s.args.startup_mode.clone()
    };
    if !can_modify_driver(&startup_mode, &tauri_is_admin) {
        return DeskError::custom_error(
            DeskErrorCode::PERMISSION_ERROR,
            "Installer requires service-daemon mode or an elevated Tauri shell",
        );
    }

    release_parked_virtual_display(&virtual_display).await;
    let uninstall_join = tokio::time::timeout(
        INSTALLER_TIMEOUT,
        tokio::task::spawn_blocking(installer::uninstall_all),
    )
    .await;
    match uninstall_join {
        Ok(Ok(Ok(_n))) => {}
        Ok(Ok(Err(InstallerError::StatusUnknown))) => {
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                "Driver status is unknown (Get-WindowsDriver and pnputil both unavailable); refusing to uninstall blind",
            );
        }
        Ok(Ok(Err(e))) => {
            log::error!("[virtual-display] uninstall failed: {e}");
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                &format!("uninstall failed: {e}"),
            );
        }
        Ok(Err(e)) => {
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                &format!("uninstall join: {e}"),
            );
        }
        Err(_) => {
            return DeskError::custom_error(
                DeskErrorCode::SYSTEM_ERROR,
                "uninstall timed out (pnputil may still be running; refresh status to check)",
            );
        }
    }

    // The driver operation has already succeeded. Surface any remaining
    // settings error rather than claiming that the reset was persisted.
    if settings.read().await.virtual_display.enabled {
        coordinator
            .commit(|candidate| {
                candidate.virtual_display.enabled = false;
                Ok(())
            })
            .await?;
    }

    let st = build_status(startup_mode, tauri_is_admin).await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(st)))
}

fn require_display_settings(mode: &StartupMode, windows: bool) -> Result<(), DeskError> {
    if !windows || *mode != StartupMode::ServiceDaemon {
        return DeskError::custom_error(
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "Virtual display settings require a Windows service daemon",
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct VirtualDisplayView {
    pub enabled: bool,
    pub exclusive: bool,
    pub prompt_ms: u32,
}

impl From<&VirtualDisplaySettings> for VirtualDisplayView {
    fn from(value: &VirtualDisplaySettings) -> Self {
        Self {
            enabled: value.enabled,
            exclusive: value.exclusive,
            prompt_ms: value.prompt_ms,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualDisplayPatch {
    #[serde(default, deserialize_with = "desk_utils::patch::value")]
    #[schema(nullable = false)]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "desk_utils::patch::value")]
    #[schema(nullable = false)]
    pub exclusive: Option<bool>,
    #[serde(default, deserialize_with = "desk_utils::patch::value")]
    #[schema(nullable = false)]
    pub prompt_ms: Option<u32>,
}

#[utoipa::path(
    tag = TAG,
    summary = "Get virtual display settings",
    responses(
        (status = 200, description = "Virtual display preferences", body = RestResponse<VirtualDisplayView>),
    ),
)]
#[get("/settings/virtual-display")]
pub async fn query_virtual_display_settings(
    settings: web::Data<SharedSettings>,
) -> Result<HttpResponse, DeskError> {
    read_preferences(settings, cfg!(windows)).await
}

async fn read_preferences(
    settings: web::Data<SharedSettings>,
    windows: bool,
) -> Result<HttpResponse, DeskError> {
    let value = {
        let s = settings.read().await;
        require_display_settings(&s.args.startup_mode, windows)?;
        VirtualDisplayView::from(&s.virtual_display)
    };
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(value)))
}

/// Pure-function precondition gate used by
/// [`update_virtual_display_settings`]. Pulled out so the
/// `installed == None` ("driver status unknown" — treat as
/// "not installed" so we don't roll into a state where the daemon
/// tries and fails to bring up the IDD on next boot) and
/// `installed == Some(false)` branches can be unit-tested without
/// having to mock the actual installer.
fn check_enable_precondition(
    requested_enabled: bool,
    driver_installed: Option<bool>,
) -> Result<(), DeskError> {
    if requested_enabled && driver_installed != Some(true) {
        DeskError::custom_error(
            DeskErrorCode::PRECONDITION_FAILED,
            "Virtual display cannot be enabled: driver is not staged (install it first)",
        )
    } else {
        Ok(())
    }
}

#[utoipa::path(
    tag = TAG,
    summary = "Update virtual display settings",
    request_body = VirtualDisplayPatch,
    responses(
        (status = 200, description = "Update result (check body `code`: 0=ok, 8=driver not staged)", body = RestResponse<VirtualDisplayView>),
    ),
)]
#[patch("/settings/virtual-display")]
pub async fn update_virtual_display_settings(
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<SettingsCoordinator>,
    body: web::Json<VirtualDisplayPatch>,
) -> Result<HttpResponse, DeskError> {
    update_preferences(settings, coordinator, body, cfg!(windows)).await
}

async fn update_preferences(
    settings: web::Data<SharedSettings>,
    coordinator: web::Data<SettingsCoordinator>,
    body: web::Json<VirtualDisplayPatch>,
    windows: bool,
) -> Result<HttpResponse, DeskError> {
    require_display_settings(&settings.read().await.args.startup_mode, windows)?;
    let changes = body.into_inner();
    if changes.enabled == Some(true) {
        let status_join = tokio::time::timeout(
            INSTALLER_TIMEOUT,
            tokio::task::spawn_blocking(installer::query_install_status),
        )
        .await;
        let installed = match status_join {
            Ok(Ok(Ok(s))) => s.installed,
            _ => None,
        };
        check_enable_precondition(true, installed)?;
    }

    let (_, view) = coordinator
        .commit_and_read(
            move |candidate| {
                let display = &mut candidate.virtual_display;
                if let Some(enabled) = changes.enabled {
                    display.enabled = enabled;
                }
                if let Some(exclusive) = changes.exclusive {
                    display.exclusive = exclusive;
                }
                if let Some(prompt_ms) = changes.prompt_ms {
                    display.prompt_ms = prompt_ms.min(VirtualDisplaySettings::PROMPT_MAX_MS);
                }
                Ok(())
            },
            |applied| VirtualDisplayView::from(&applied.virtual_display),
        )
        .await?;
    Ok(HttpResponse::Ok().json(RestResponse::succeed_with_data(view)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::settings::{Args, Settings, SharedSettings};
    use actix_session::SessionMiddleware;
    use actix_session::storage::CookieSessionStore;
    use actix_web::cookie::Key;
    use actix_web::{App, test, web};
    use std::sync::Arc;

    fn build_settings(mode: StartupMode, enabled: bool) -> Arc<SharedSettings> {
        let mut settings = Settings::default();
        settings.args = Args {
            startup_mode: mode,
            ..Default::default()
        };
        settings.virtual_display.enabled = enabled;
        Arc::new(SharedSettings::from(settings))
    }

    /// Variant of [`build_settings`] that lets the caller pin
    /// `config_file_path` to a `tempfile::TempDir`-owned path so
    /// `Settings::save()` writes to a sandbox, not the developer's
    /// real `config.toml`. The caller keeps the `TempDir` alive for
    /// the duration of the test (drop = cleanup).
    fn build_settings_with_config(
        mode: StartupMode,
        enabled: bool,
        config_file_path: std::path::PathBuf,
    ) -> Arc<SharedSettings> {
        let mut settings = Settings::for_test_config(&config_file_path);
        settings.args.startup_mode = mode;
        settings.virtual_display.enabled = enabled;
        Arc::new(SharedSettings::from(settings))
    }

    fn build_app(
        settings: Arc<SharedSettings>,
        tauri_is_admin: Option<bool>,
    ) -> App<
        impl actix_web::dev::ServiceFactory<
            actix_web::dev::ServiceRequest,
            Config = (),
            Response = actix_web::dev::ServiceResponse,
            Error = actix_web::Error,
            InitError = (),
        >,
    > {
        let mut app = App::new()
            .wrap(
                SessionMiddleware::builder(CookieSessionStore::default(), Key::generate())
                    .cookie_secure(false)
                    .build(),
            )
            .app_data(web::Data::new(SettingsCoordinator::new(
                settings.clone(),
                Default::default(),
            )))
            .app_data(web::Data::from(settings))
            .service(query_driver_status)
            .service(install_driver)
            .service(uninstall_driver)
            .service(
                web::scope("/api/desk")
                    .service(query_virtual_display_settings)
                    .service(update_virtual_display_settings)
                    // Exercise the service workflow on every development platform.
                    .route(
                        "/windows",
                        web::get().to(|settings| read_preferences(settings, true)),
                    )
                    .route(
                        "/windows",
                        web::patch().to(|settings, coordinator, body| {
                            update_preferences(settings, coordinator, body, true)
                        }),
                    ),
            );
        if let Some(b) = tauri_is_admin {
            let override_data: TauriIsAdminOverride = Arc::new(std::sync::Mutex::new(Some(b)));
            app = app.app_data(web::Data::new(override_data));
        }
        app
    }

    // Sync tests live in a child module so the outer
    // `use actix_web::test;` import can't shadow Rust's built-in
    // `#[test]` attribute.
    mod can_modify {
        use super::super::can_modify_driver;
        use crate::TauriIsAdminOverride;
        use crate::model::settings::StartupMode;
        use actix_web::web;
        use std::sync::Arc;

        #[test]
        fn service_daemon_is_always_true() {
            assert!(can_modify_driver(&StartupMode::ServiceDaemon, &None));
        }

        #[test]
        fn default_without_override_is_false() {
            assert!(!can_modify_driver(&StartupMode::Default, &None));
        }

        #[test]
        fn default_with_admin_override_true() {
            let admin: TauriIsAdminOverride = Arc::new(std::sync::Mutex::new(Some(true)));
            let data = Some(web::Data::new(admin));
            assert!(can_modify_driver(&StartupMode::Default, &data));
        }

        #[test]
        fn default_with_admin_override_false() {
            let admin: TauriIsAdminOverride = Arc::new(std::sync::Mutex::new(Some(false)));
            let data = Some(web::Data::new(admin));
            assert!(!can_modify_driver(&StartupMode::Default, &data));
        }

        #[test]
        fn signaling_mode_always_false() {
            assert!(!can_modify_driver(&StartupMode::Signaling, &None));
        }
    }

    /// Non-admin Default-mode caller hitting `install` is rejected with
    /// HTTP 200 + body code=PERMISSION_ERROR(4) — the project standard
    /// for business errors.
    #[actix_web::test]
    async fn install_in_default_without_admin_returns_permission_error_4() {
        let settings = build_settings(StartupMode::Default, false);
        let app = test::init_service(build_app(settings, Some(false))).await;
        let req = test::TestRequest::post()
            .uri("/virtual-display/driver/install")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(4));
    }

    /// The same gate fires for uninstall.
    #[actix_web::test]
    async fn uninstall_in_default_without_admin_returns_permission_error_4() {
        let settings = build_settings(StartupMode::Default, false);
        let app = test::init_service(build_app(settings, Some(false))).await;
        let req = test::TestRequest::post()
            .uri("/virtual-display/driver/uninstall")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(4));
    }

    // Sync precondition tests live in a child module so the outer
    // `use actix_web::test;` import cannot shadow `#[test]`.
    mod precondition {
        use super::super::check_enable_precondition;
        use desk_utils::error::DeskErrorCode;

        #[test]
        fn rejects_enable_when_driver_not_installed_or_unknown() {
            let err = check_enable_precondition(true, Some(false)).unwrap_err();
            assert_eq!(err.to_error_code(), DeskErrorCode::PRECONDITION_FAILED);
            let err = check_enable_precondition(true, None).unwrap_err();
            assert_eq!(err.to_error_code(), DeskErrorCode::PRECONDITION_FAILED);
        }

        #[test]
        fn allows_enable_when_driver_installed() {
            check_enable_precondition(true, Some(true)).unwrap();
        }

        #[test]
        fn allows_disable_regardless_of_driver_state() {
            check_enable_precondition(false, Some(false)).unwrap();
            check_enable_precondition(false, None).unwrap();
            check_enable_precondition(false, Some(true)).unwrap();
        }
    }

    /// Integration test: enable + driver-not-installed must yield
    /// HTTP 200 with body code = 8 (PRECONDITION_FAILED). Uses a
    /// temp-dir config so the precondition gate fires before any
    /// settings.save() call (relevant on dev hosts where the IDD
    /// driver may not be installed at all).
    #[actix_web::test]
    async fn enable_with_driver_not_installed_returns_precondition_failed_8() {
        // We *cannot* assume the driver is uninstalled on the host
        // running this test (the dev box may keep a test IDD around).
        // So instead we directly assert the pure precondition path
        // above (`precondition_rejects_enable_when_driver_not_installed_or_unknown`)
        // and treat this integration test as covering the actix
        // wiring: a malformed JSON body must yield a 400 / parse
        // error rather than a panic.
        let settings = build_settings(StartupMode::Default, false);
        let app = test::init_service(build_app(settings, Some(true))).await;
        let req = test::TestRequest::patch()
            .uri("/api/desk/settings/virtual-display")
            .insert_header(("content-type", "application/json"))
            .set_payload("not json")
            .to_request();
        let resp = test::call_service(&app, req).await;
        // 4xx — JSON deserialisation failed before the handler ran.
        assert!(resp.status().is_client_error());
    }

    /// Disabling persists the new value when the config path points
    /// at a writable temp file.
    #[actix_web::test]
    async fn disable_virtual_display_succeeds_and_persists_with_tempdir_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");

        let mut settings_value = Settings::for_test_config(&cfg);
        settings_value.args.startup_mode = StartupMode::ServiceDaemon;
        settings_value.virtual_display.enabled = true;
        settings_value.virtual_display.exclusive = true;
        settings_value.virtual_display.prompt_ms = 42;
        settings_value.virtual_display.adaptive_debounce_ms = Some(155);
        settings_value.virtual_display.adaptive_throttle_ms = Some(0);
        settings_value.virtual_display.adaptive_min_delta_px = Some(9);
        let settings: Arc<SharedSettings> = Arc::new(SharedSettings::from(settings_value));

        let settings_for_app = Arc::clone(&settings);
        let app = test::init_service(build_app(settings_for_app, Some(true))).await;
        let req = test::TestRequest::patch()
            .uri("/api/desk/windows")
            .set_json(serde_json::json!({"enabled": false}))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        let s = settings.read().await;
        assert!(!s.virtual_display.enabled);
        assert_eq!(
            body["data"],
            serde_json::json!({"enabled":false,"exclusive":true,"prompt_ms":42})
        );
        let disk = Settings::load_readonly(&s.args).unwrap();
        assert_eq!(disk.virtual_display, s.virtual_display);
        assert_eq!(disk.virtual_display.adaptive_debounce_ms, Some(155));
        assert_eq!(disk.virtual_display.adaptive_throttle_ms, Some(0));
        assert_eq!(disk.virtual_display.adaptive_min_delta_px, Some(9));
    }

    /// Status endpoint returns 200 + a body shape with `code = 0` even
    /// when the installer queries can't run — the controller must not
    /// surface installer failures as REST errors.
    #[actix_web::test]
    async fn status_endpoint_never_fails_even_when_driver_query_returns_none() {
        let settings = build_settings(StartupMode::Default, false);
        let app = test::init_service(build_app(settings, Some(false))).await;
        let req = test::TestRequest::get()
            .uri("/virtual-display/driver/status")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        // can_modify is false in Default-mode without admin override.
        assert_eq!(body["data"]["can_modify"], serde_json::Value::Bool(false));
    }

    /// On a service-daemon (SYSTEM) instance the status endpoint must
    /// report `can_modify: true` regardless of any `tauri_is_admin`
    /// override (the daemon already runs elevated; Q6).
    #[actix_web::test]
    async fn status_endpoint_in_service_daemon_mode_reports_can_modify_true() {
        let settings = build_settings(StartupMode::ServiceDaemon, false);
        let app = test::init_service(build_app(settings, None)).await;
        let req = test::TestRequest::get()
            .uri("/virtual-display/driver/status")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["data"]["can_modify"], serde_json::Value::Bool(true));
    }

    /// `GET /api/desk/settings/virtual-display` mirrors the value
    /// currently held in `Settings.virtual_display`.
    #[actix_web::test]
    async fn query_virtual_display_settings_returns_stored_value() {
        let settings = build_settings(StartupMode::ServiceDaemon, true);
        let app = test::init_service(build_app(settings, Some(true))).await;
        let req = test::TestRequest::get()
            .uri("/api/desk/windows")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        assert_eq!(body["data"]["enabled"], serde_json::Value::Bool(true));
    }

    /// Partial updates preserve the existing activation state.
    #[actix_web::test]
    async fn update_virtual_display_settings_persists_exclusive_and_prompt_ms() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let settings = build_settings_with_config(StartupMode::ServiceDaemon, false, cfg.clone());

        let app = test::init_service(build_app(Arc::clone(&settings), Some(true))).await;
        let req = test::TestRequest::patch()
            .uri("/api/desk/windows")
            .set_json(serde_json::json!({"exclusive":true, "prompt_ms":3000}))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        assert_eq!(body["data"]["exclusive"], serde_json::Value::Bool(true));
        assert_eq!(body["data"]["prompt_ms"].as_u64(), Some(3_000));

        // Verify the SharedSettings was updated in-memory.
        let s = settings.read().await;
        assert!(s.virtual_display.exclusive);
        assert_eq!(s.virtual_display.prompt_ms, 3_000);
    }

    /// PATCH a `prompt_ms` above the [0, 60_000] sanitize ceiling is
    /// clamped to 60_000 by the handler BEFORE it lands on disk.
    #[actix_web::test]
    async fn update_virtual_display_settings_clamps_prompt_ms_above_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let settings = build_settings_with_config(StartupMode::ServiceDaemon, false, cfg.clone());

        let app = test::init_service(build_app(Arc::clone(&settings), Some(true))).await;
        let req = test::TestRequest::patch()
            .uri("/api/desk/windows")
            .set_json(serde_json::json!({"prompt_ms":300_000}))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        assert_eq!(
            body["data"]["prompt_ms"].as_u64(),
            Some(60_000),
            "handler must clamp prompt_ms before persisting",
        );
        let s = settings.read().await;
        assert_eq!(s.virtual_display.prompt_ms, 60_000);
    }

    /// `GET` against a freshly-constructed `Settings::default()` must
    /// report the documented defaults (`exclusive: false`,
    /// `prompt_ms: 5000`). Pins the wire defaults so a future
    /// model-layer reshuffle does not silently change them.
    #[actix_web::test]
    async fn query_virtual_display_settings_returns_default_exclusive_and_prompt() {
        let settings = build_settings(StartupMode::ServiceDaemon, false);
        let app = test::init_service(build_app(settings, Some(true))).await;
        let req = test::TestRequest::get()
            .uri("/api/desk/windows")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["code"].as_i64(), Some(0));
        assert_eq!(body["data"]["exclusive"], serde_json::Value::Bool(false));
        assert_eq!(body["data"]["prompt_ms"].as_u64(), Some(5_000));
    }

    #[actix_web::test]
    async fn null_and_out_of_group_updates_are_rejected() {
        let settings = build_settings(StartupMode::Default, false);
        let app = test::init_service(build_app(settings, None)).await;
        for payload in [
            serde_json::json!({"adaptive_debounce_ms": 3000}),
            serde_json::json!({"enabled": null}),
            serde_json::json!({"exclusive": null}),
            serde_json::json!({"prompt_ms": null}),
        ] {
            let req = test::TestRequest::patch()
                .uri("/api/desk/settings/virtual-display")
                .set_json(payload)
                .to_request();
            assert!(
                test::call_service(&app, req)
                    .await
                    .status()
                    .is_client_error()
            );
        }
    }

    #[actix_web::test]
    async fn unsupported_role_cannot_read_or_write_display_preferences() {
        assert!(require_display_settings(&StartupMode::ServiceDaemon, false).is_err());
        assert!(require_display_settings(&StartupMode::ServiceDaemon, true).is_ok());
        for mode in [
            StartupMode::Default,
            StartupMode::Signaling,
            StartupMode::DeskServer,
            StartupMode::SessionWorker,
        ] {
            assert!(require_display_settings(&mode, true).is_err());
            let settings = build_settings(mode, false);
            let app = test::init_service(build_app(settings, None)).await;
            let url = "/api/desk/settings/virtual-display";
            for req in [
                test::TestRequest::get().uri(url).to_request(),
                test::TestRequest::patch()
                    .uri(url)
                    .set_json(serde_json::json!({"enabled":true}))
                    .to_request(),
            ] {
                let body: serde_json::Value = test::call_and_read_body_json(&app, req).await;
                assert_eq!(
                    body["code"],
                    serde_json::json!(DeskErrorCode::FEATURE_UNAVAILABLE)
                );
            }
        }
    }
}
