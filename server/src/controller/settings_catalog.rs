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

// A pristine in-memory snapshot includes host-specific defaults such as the
// enabled AI gate. Never read the settings file or serialize the live host.
static DEFAULTS: std::sync::LazyLock<Settings> = std::sync::LazyLock::new(Settings::default);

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
        } else if matches!(group, "signal-token" | "deployment")
            || matches!(
                key,
                "ai_gateway_profiles.profiles" | "approval_gateway_profiles.profiles"
            )
        {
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
    let text =
        |value: &Option<String>| optional(value.as_ref().is_some_and(|v| !v.trim().is_empty()));
    let sys = &s.system;
    let fixed = SettingOrigin::from_difference;
    macro_rules! fields {
        ($roles:expr, $group:literal, $section:ident, $($field:ident),+ $(,)?) => {
            $(add($roles, $group, concat!(stringify!($section), ".", stringify!($field)),
                fixed(s.$section.$field != DEFAULTS.$section.$field));)+
        };
    }
    fields!(
        &["default", "signaling", "desk-server"],
        "system",
        system,
        listen_addr_ipv4,
        listen_addr_ipv6,
        enable_ipv6,
        port
    );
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
        optional(sys.telemetry_consent.is_some()),
    );
    fields!(HOST, "system", system, host_access_indicator_enabled);
    add(
        HOST,
        "system",
        "desk.display_name",
        text(&s.desk.display_name),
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
        text(&sys.manager_url),
    );
    add(
        HOST,
        "outbound",
        "system.signaling_url",
        text(&sys.signaling_url),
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
    fields!(HOST, "outbound", system, require_secure_signaling);
    fields!(
        ALL,
        "log",
        log,
        log_level,
        traceback,
        log_retention_days,
        log_cleanup_threshold_percent,
        log_cleanup_interval_hours
    );
    fields!(
        &["default", "signaling"],
        "turn",
        turn,
        enable_turn,
        realm,
        interfaces,
        relay_min_port,
        relay_max_port
    );
    fields!(HOST, "traversal", turn_client, traversal_mode);
    add(
        HOST,
        "terminal",
        "terminal.current_terminal",
        optional(s.terminal.current_terminal.is_some()),
    );
    fields!(
        HOST,
        "desktop",
        desk,
        video_device_name,
        video_quality,
        video_fps,
        show_mouse,
        enable_dirty_rect,
        adaptive_bitrate
    );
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
        fixed(
            security.approval_timeout.is_some()
                && security.approval_timeout != DEFAULTS.security.approval_timeout,
        ),
    );
    fields!(ALL, "ai-policy", ai_agent, enabled);
    fields!(
        HOST,
        "ai-policy",
        ai_policy,
        exec_enabled,
        max_concurrent_executions,
        max_background_executions,
        max_command_runtime_seconds,
        exec_pty_enabled,
        interactive_elevation_enabled,
        allow_secrets_over_lan_plain_ws
    );
    fields!(
        HOST,
        "ai-policy",
        collection_policy,
        allow_logs,
        allow_screen
    );
    fields!(
        HOST,
        "ai-policy",
        computer_use,
        enabled,
        observe,
        office_semantic,
        generic_semantic_ui,
        browser_semantic,
        communication_handoff
    );
    add(
        HOST,
        "ai-policy",
        "computer_use.allowed_application_paths",
        optional(!s.computer_use.allowed_application_paths.is_empty()),
    );
    if cfg!(any(windows, target_os = "macos")) {
        fields!(HOST, "ai-policy", computer_use, raw_input_fallback);
    }
    if cfg!(target_os = "macos") {
        fields!(HOST, "ai-policy", computer_use, iwork_semantic);
    }
    if cfg!(windows) {
        fields!(
            HOST,
            "ai-policy",
            ai_policy,
            windows_sandbox_label_idle_minutes
        );
        fields!(
            DAEMON,
            "virtual",
            virtual_display,
            enabled,
            exclusive,
            prompt_ms
        );
    }
    for (key, origin) in flag_origins(s) {
        let (roles, group) = if key == "agent_session_upload_dir" {
            (HOST, "ai-policy")
        } else if key.starts_with("ui_readback_")
            || matches!(
                key,
                "max_ancestor_depth" | "max_ancestor_labels" | "max_context_ancestors"
            )
        {
            (HOST, "computer_use")
        } else if key.starts_with("worker_") {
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
    fn ui_ancestor_settings_share_the_computer_use_section() {
        let mut s = Settings::default();
        s.system.max_ancestor_depth = Some(0);
        let catalog = build_catalog(&s);
        for key in [
            "max_ancestor_depth",
            "max_ancestor_labels",
            "max_context_ancestors",
        ] {
            let row = catalog
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap();
            assert_eq!(row.group, "computer_use");
            assert_eq!(row.access, SettingAccess::Editable);
            assert_eq!(
                row.origin,
                Some(if key == "max_ancestor_depth" {
                    SettingOrigin::Overridden
                } else {
                    SettingOrigin::Default
                })
            );
        }
    }

    #[test]
    fn ui_readback_settings_share_the_computer_use_section_and_track_explicit_zero() {
        let mut s = Settings::default();
        s.system.ui_readback_retries = Some(0);
        let catalog = build_catalog(&s);
        let rows: Vec<_> = catalog
            .entries
            .iter()
            .filter(|e| e.key.starts_with("ui_readback_"))
            .collect();
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .all(|e| e.group == "computer_use" && e.access == SettingAccess::Editable)
        );
        let custom = catalog.filtered(&CatalogQuery {
            view: Some(CatalogView::Customized),
        });
        assert_eq!(
            custom
                .entries
                .iter()
                .filter(|e| e.key.starts_with("ui_readback_"))
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            ["ui_readback_retries"]
        );
        s.args.startup_mode = StartupMode::Signaling;
        assert!(
            build_catalog(&s)
                .entries
                .iter()
                .filter(|e| e.key.starts_with("ui_readback_"))
                .all(|e| e.access == SettingAccess::Inapplicable && e.origin.is_none())
        );
    }

    #[test]
    fn customized_host_tracks_real_defaults_explicit_overrides_and_applicable_roles() {
        use std::collections::BTreeSet;
        let keys = |s: &Settings| {
            build_catalog(s)
                .filtered(&CatalogQuery {
                    view: Some(CatalogView::Customized),
                })
                .entries
                .into_iter()
                .map(|entry| entry.key)
                .collect::<BTreeSet<_>>()
        };
        let mut s = Settings::default();
        s.security.approval_timeout = None;
        s.system.manager_url = Some("  ".into());
        s.desk.display_name = Some(String::new());
        s.desk.adaptive_web_page_resolution = true;
        s.ai_agent.revision += 1;
        s.computer_use.revision += 1;
        assert!(keys(&s).is_empty());
        s.system.port += 1;
        s.system.require_secure_signaling = false;
        s.system.telemetry_consent = Some(false);
        s.system.auto_start = Some(false);
        s.log.traceback = false;
        s.turn.enable_turn = false;
        s.desk.video_fps += 1;
        s.security.approval_timeout = Some(0);
        s.security.allow_terminal = Some(false);
        s.ai_agent.enabled = false;
        s.ai_policy.exec_enabled = true;
        s.collection_policy.allow_logs = true;
        s.computer_use.enabled = !s.computer_use.enabled;
        let mut expected = [
            "system.port",
            "system.require_secure_signaling",
            "system.telemetry_consent",
            "log.traceback",
            "turn.enable_turn",
            "desk.video_fps",
            "security.approval_timeout",
            "security.allow_terminal",
            "ai_agent.enabled",
            "ai_policy.exec_enabled",
            "collection_policy.allow_logs",
            "computer_use.enabled",
        ]
        .map(String::from)
        .into_iter()
        .collect::<BTreeSet<_>>();
        if !cfg!(target_os = "macos") {
            expected.insert("system.auto_start".into());
        }
        assert_eq!(keys(&s), expected);
        s.args.startup_mode = StartupMode::ServiceDaemon;
        expected.retain(|name| {
            !matches!(
                name.as_str(),
                "system.port" | "system.auto_start" | "turn.enable_turn"
            )
        });
        assert_eq!(keys(&s), expected);
        s.ai_agent.enabled = DEFAULTS.ai_agent.enabled;
        s.security.approval_timeout = DEFAULTS.security.approval_timeout;
        expected.remove("ai_agent.enabled");
        expected.remove("security.approval_timeout");
        assert_eq!(keys(&s), expected);
    }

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
                cfg!(any(windows, target_os = "macos"))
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

    #[test]
    fn agent_session_upload_dir_belongs_to_ai_policy_group() {
        let mut s = Settings::default();
        let catalog = build_catalog(&s);
        let row = catalog
            .entries
            .iter()
            .find(|entry| entry.key == "agent_session_upload_dir")
            .unwrap();
        assert_eq!(row.group, "ai-policy");
        assert_eq!(row.origin, Some(SettingOrigin::Default));

        s.system.agent_session_upload_dir = Some("relative/bad".into());
        let catalog = build_catalog(&s);
        let row = catalog
            .entries
            .iter()
            .find(|entry| entry.key == "agent_session_upload_dir")
            .unwrap();
        assert_eq!(row.origin, Some(SettingOrigin::Invalid));
    }
}
