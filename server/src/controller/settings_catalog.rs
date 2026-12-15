//! The authenticated desk API exposes metadata only, even for hidden roles.
mod signal;

use super::settings_flags::flag_origins;
use crate::model::settings::{Settings, SharedSettings, StartupMode};
use actix_web::{HttpResponse, get, web};
use desk_utils::{
    rest::RestResponse,
    settings_catalog::{CatalogQuery, SettingAccess, SettingOrigin, SettingsCatalog},
};

const ALL: &[&str] = &["default", "signaling", "desk-server", "service-daemon"];
const HOST: &[&str] = &["default", "desk-server", "service-daemon"];
const SIGNAL: &[&str] = &["default", "signaling", "service-daemon"];
const DAEMON: &[&str] = &["service-daemon"];

fn build_catalog(s: &Settings) -> SettingsCatalog {
    let mut catalog = SettingsCatalog::default();
    let mode = &s.args.startup_mode;
    if *mode == StartupMode::SessionWorker {
        return catalog;
    }
    let mut add = |roles: &[&str], group: &str, key: &str, origin: SettingOrigin| {
        let scope = if roles == SIGNAL { "signal" } else { "local" };
        let entry = catalog.add(scope, group, key, origin);
        entry.applicable_roles = roles.iter().map(|r| r.to_string()).collect();
        if !roles.contains(&mode.as_ref()) {
            entry.access = SettingAccess::Inapplicable;
            entry.origin = None;
        } else if matches!(group, "signal-token" | "deployment") {
            entry.access = SettingAccess::ReadOnly;
        }
    };
    for key in ["LAD_*", "--startup-mode", "--config-file-path"] {
        add(ALL, "deployment", key, SettingOrigin::Required);
    }
    for key in ["desk.private_screen.*", "desk.adaptive_web_page_resolution"] {
        add(HOST, "deployment", key, SettingOrigin::Required);
    }
    let optional = SettingOrigin::from_override;
    let sys = &s.system;
    for key in [
        "listen_addr_ipv4",
        "listen_addr_ipv6",
        "enable_ipv6",
        "port",
    ] {
        add(
            &["default", "signaling", "desk-server"],
            "system",
            &format!("system.{key}"),
            SettingOrigin::Required,
        );
    }
    add(
        &["default"],
        "system",
        "system.auto_start",
        if cfg!(target_os = "macos") {
            SettingOrigin::Required
        } else {
            optional(sys.auto_start.is_some())
        },
    );
    add(
        ALL,
        "system",
        "system.telemetry_consent",
        SettingOrigin::Required,
    );
    add(
        HOST,
        "system",
        "system.host_access_indicator_enabled",
        SettingOrigin::Required,
    );
    add(
        HOST,
        "system",
        "desk.display_name",
        optional(s.desk.display_name.is_some()),
    );
    add(
        HOST,
        "outbound",
        "system.manager_enabled",
        optional(sys.manager_enabled.is_some()),
    );
    add(
        HOST,
        "outbound",
        "system.manager_url",
        optional(sys.manager_url.is_some()),
    );
    add(
        HOST,
        "outbound",
        "system.signaling_url",
        optional(sys.signaling_url.is_some()),
    );
    for (key, token) in [
        ("system.signaling_token", sys.signaling_token.as_deref()),
        ("system.manager_api_token", sys.manager_api_token.as_deref()),
    ] {
        add(
            HOST,
            "outbound",
            key,
            optional(token.is_some_and(|s| !s.is_empty())),
        );
    }
    add(
        HOST,
        "outbound",
        "system.require_secure_signaling",
        SettingOrigin::Required,
    );
    for key in [
        "log_level",
        "traceback",
        "log_retention_days",
        "log_cleanup_threshold_percent",
        "log_cleanup_interval_hours",
    ] {
        add(ALL, "log", &format!("log.{key}"), SettingOrigin::Required);
    }
    for key in [
        "enable_turn",
        "realm",
        "interfaces",
        "relay_min_port",
        "relay_max_port",
    ] {
        add(
            &["default", "signaling"],
            "turn",
            &format!("turn.{key}"),
            SettingOrigin::Required,
        );
    }
    add(
        HOST,
        "traversal",
        "turn_client.traversal_mode",
        SettingOrigin::Required,
    );
    add(
        HOST,
        "terminal",
        "terminal.current_terminal",
        optional(s.terminal.current_terminal.is_some()),
    );
    for key in [
        "video_device_name",
        "video_quality",
        "video_fps",
        "show_mouse",
        "enable_dirty_rect",
        "adaptive_bitrate",
    ] {
        add(
            HOST,
            "desktop",
            &format!("desk.{key}"),
            SettingOrigin::Required,
        );
    }
    for (key, present) in [
        ("image_capture", s.desk.image_capture.is_some()),
        ("audio_capture", s.desk.audio_capture.is_some()),
        ("video_encoder", s.desk.video_encoder.is_some()),
        ("audio_encoder", s.desk.audio_encoder.is_some()),
        ("audio_device", s.desk.audio_device.is_some()),
    ] {
        add(HOST, "desktop", &format!("desk.{key}"), optional(present));
    }
    if cfg!(target_os = "linux") {
        add(
            HOST,
            "desktop",
            "desk.wayland_control_mode",
            optional(s.desk.wayland_control_mode.is_some()),
        );
    }
    let security = &s.security;
    for (key, value) in [
        ("allow_remote_control", security.allow_remote_control),
        ("allow_clipboard_sync", security.allow_clipboard_sync),
        (
            "allow_system_audio_capture",
            security.allow_system_audio_capture,
        ),
        ("allow_private_screen", security.allow_private_screen),
        ("allow_whiteboard", security.allow_whiteboard),
        ("allow_terminal", security.allow_terminal),
        ("allow_file_browse", security.allow_file_browse),
        ("allow_file_delete", security.allow_file_delete),
        ("allow_file_transfer", security.allow_file_transfer),
    ] {
        add(
            HOST,
            "security",
            &format!("security.{key}"),
            optional(value.is_some()),
        );
    }
    add(
        HOST,
        "security",
        "security.approval_timeout",
        SettingOrigin::Required,
    );
    add(
        ALL,
        "ai-policy",
        "ai_agent.enabled",
        SettingOrigin::Required,
    );
    for key in [
        "ai_policy.exec_enabled",
        "ai_policy.max_concurrent_executions",
        "ai_policy.max_background_executions",
        "ai_policy.max_command_runtime_seconds",
        "ai_policy.exec_pty_enabled",
        "ai_policy.interactive_elevation_enabled",
        "ai_policy.allow_secrets_over_lan_plain_ws",
        "collection_policy.allow_logs",
        "collection_policy.allow_screen",
        "computer_use.enabled",
        "computer_use.observe",
        "computer_use.office_semantic",
        "computer_use.generic_semantic_ui",
        "computer_use.browser_semantic",
        "computer_use.communication_handoff",
    ] {
        add(HOST, "ai-policy", key, SettingOrigin::Required);
    }
    add(
        HOST,
        "ai-policy",
        "computer_use.allowed_application_paths",
        optional(!s.computer_use.allowed_application_paths.is_empty()),
    );
    if cfg!(target_os = "macos") {
        add(
            HOST,
            "ai-policy",
            "computer_use.iwork_semantic",
            SettingOrigin::Required,
        );
    }
    if cfg!(windows) {
        for key in [
            "ai_policy.windows_sandbox_label_idle_minutes",
            "computer_use.raw_input_fallback",
        ] {
            add(HOST, "ai-policy", key, SettingOrigin::Required);
        }
        for key in ["enabled", "exclusive", "prompt_ms"] {
            add(
                DAEMON,
                "virtual",
                &format!("virtual_display.{key}"),
                SettingOrigin::Required,
            );
        }
    }
    for (key, origin) in flag_origins(s) {
        let (roles, group) = if key.starts_with("worker_") {
            (DAEMON, "watchdog")
        } else if key.starts_with("webrtc_") {
            (HOST, "ice")
        } else if key == "tokio_console_enabled" {
            (ALL, "debug")
        } else if key == "enable_d3d_debug" {
            (HOST, "debug")
        } else if key == "adaptive_throttle_ms" {
            (DAEMON, "display")
        } else if key.starts_with("adaptive_") {
            (HOST, "display")
        } else {
            (HOST, "encoders")
        };
        add(roles, group, key, origin);
    }
    signal::append(&s.global_config, |group, key, origin| {
        add(SIGNAL, group, key, origin)
    });
    catalog
}

#[utoipa::path(tag="SettingsCatalog", params(CatalogQuery),responses(
    (status=200, description="Settings metadata without secrets or values", body=RestResponse<SettingsCatalog>),
))]
#[get("/settings/catalog")]
pub async fn get_settings_catalog(
    settings: web::Data<SharedSettings>,
    query: web::Query<CatalogQuery>,
) -> HttpResponse {
    let catalog = {
        let s = settings.read().await;
        build_catalog(&s)
    };
    HttpResponse::Ok().json(RestResponse::succeed_with_data(catalog.filtered(&query)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_utils::settings_catalog::CatalogView;
    #[test]
    fn role_explanations_do_not_reveal_overrides() {
        let mut s = Settings::default();
        s.system.manager_enabled = Some(false);
        s.system.manager_api_token = Some("never-return-this".into());
        s.computer_use.allowed_application_paths = vec!["/never-return-this".into()];
        for role in [
            StartupMode::Default,
            StartupMode::DeskServer,
            StartupMode::ServiceDaemon,
            StartupMode::Signaling,
        ] {
            s.args.startup_mode = role;
            let c = build_catalog(&s);
            let keys: std::collections::HashSet<_> =
                c.entries.iter().map(|e| e.key.as_str()).collect();
            assert_eq!(keys.len(), c.entries.len());
            assert!(
                !serde_json::to_string(&c)
                    .unwrap()
                    .contains("never-return-this")
            );
            let access = |key: &str| c.entries.iter().find(|e| e.key == key).unwrap().access;
            assert_eq!(access("LAD_*"), SettingAccess::ReadOnly);
            assert_eq!(access("ai_agent.enabled"), SettingAccess::Editable);
            assert_eq!(
                access("ai_policy.exec_enabled") == SettingAccess::Editable,
                s.args.startup_mode != StartupMode::Signaling
            );
            assert_eq!(
                access("system.local_signaling_token") == SettingAccess::ReadOnly,
                s.args.startup_mode != StartupMode::DeskServer
            );
            let e = c
                .entries
                .iter()
                .find(|e| e.key == "system.manager_enabled")
                .unwrap();
            let visible = s.args.startup_mode != StartupMode::Signaling;
            assert_eq!(e.origin, visible.then_some(SettingOrigin::Overridden));
            assert_eq!(
                keys.contains("computer_use.raw_input_fallback"),
                cfg!(windows)
            );
            assert_eq!(
                keys.contains("computer_use.iwork_semantic"),
                cfg!(target_os = "macos")
            );
            let custom = c.filtered(&CatalogQuery {
                view: Some(CatalogView::Customized),
            });
            for key in [
                "system.manager_enabled",
                "system.manager_api_token",
                "computer_use.allowed_application_paths",
            ] {
                assert_eq!(custom.entries.iter().any(|e| e.key == key), visible);
            }
        }
    }
}
