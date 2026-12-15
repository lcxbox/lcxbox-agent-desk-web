//! Routing of external-origin navigations to the OS default browser.
//!
//! The main webview loads the desk-server frontend from an external HTTP
//! origin. A plain `window.open(url, "_blank")` to another origin (for example
//! the manager console) is swallowed by the webview and never reaches the
//! system browser, so the frontend falls back to a top-level navigation. This
//! module intercepts such navigations: anything leaving the app's own frontend
//! origin is handed to the OS browser and cancelled in-webview, while
//! same-origin navigations proceed normally.

use tauri::{
    AppHandle, Runtime, Url, WebviewUrl, WebviewWindowBuilder, Wry,
    webview::{NewWindowFeatures, NewWindowResponse},
};
use tauri_plugin_opener::OpenerExt;

pub(crate) const AGENT_WINDOW_PREFIX: &str = "agent-page-";

fn is_agent_page(target: &Url, frontend: &Url) -> bool {
    if !matches!(target.scheme(), "http" | "https")
        || is_external_navigation(target, frontend)
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return false;
    }
    let path = target
        .path()
        .strip_prefix("/console")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(target.path());
    matches!(
        path,
        "/ai-agent/personalization" | "/ai-agent/skills" | "/schedules" | "/system/ai-model"
    ) || path
        .strip_prefix("/desk/device/")
        .and_then(|rest| rest.strip_suffix("/browser-setup"))
        .is_some_and(|device| !device.is_empty() && !device.contains('/'))
}

/// Keep internal pages in the opener's browser session. The platform supplies
/// the target URL after the related webview has been returned to it.
pub(crate) fn frontend_window<'a>(
    app: &'a AppHandle,
    label: &str,
    mut frontend: Url,
    popup: Option<NewWindowFeatures>,
) -> WebviewWindowBuilder<'a, Wry, AppHandle> {
    let builder = if let Some(features) = popup {
        WebviewWindowBuilder::new(
            app,
            label,
            WebviewUrl::External("about:blank".parse().unwrap()),
        )
        .window_features(features)
    } else {
        WebviewWindowBuilder::new(app, label, WebviewUrl::External(frontend.clone()))
    };
    // The initial login query belongs to the main page only.
    frontend.set_query(None);
    let handle = app.clone();
    builder
        .title(rust_i18n::t!("app_title"))
        .inner_size(1200.0, 800.0)
        .center()
        .on_navigation(external_link_navigation_handler(
            handle.clone(),
            frontend.clone(),
        ))
        .on_new_window(move |target, features| {
            if !is_agent_page(&target, &frontend) {
                return NewWindowResponse::Deny;
            }
            let label = format!("{AGENT_WINDOW_PREFIX}{}", uuid::Uuid::new_v4());
            match frontend_window(&handle, &label, frontend.clone(), Some(features)).build() {
                Ok(window) => {
                    crate::webview_webrtc::enable_webrtc_if_needed(&window, &label);
                    NewWindowResponse::Create { window }
                }
                Err(error) => {
                    log::error!("Failed to open agent page: {error}");
                    NewWindowResponse::Deny
                }
            }
        })
}

/// Returns true when `target` leaves the app's own `frontend_origin`
/// (scheme + host + port) over http(s) — an external link that should open in
/// the OS browser rather than inside the webview. Non-http(s) schemes
/// (`about:`, `data:`, `blob:`, `tauri:`) are never treated as external so the
/// webview keeps handling them.
pub(crate) fn is_external_navigation(target: &Url, frontend_origin: &Url) -> bool {
    if !matches!(target.scheme(), "http" | "https") {
        return false;
    }
    (
        target.scheme(),
        target.host_str(),
        target.port_or_known_default(),
    ) != (
        frontend_origin.scheme(),
        frontend_origin.host_str(),
        frontend_origin.port_or_known_default(),
    )
}

/// Builds the `on_navigation` handler for a main webview: external-origin
/// navigations open in the OS default browser and are cancelled in-webview;
/// same-origin navigations proceed. `frontend_origin` only needs the app's own
/// URL — the comparison ignores path and query.
pub(crate) fn external_link_navigation_handler<R: Runtime>(
    app_handle: AppHandle<R>,
    frontend_origin: Url,
) -> impl Fn(&Url) -> bool + Send + 'static {
    move |url| {
        if is_external_navigation(url, &frontend_origin) {
            if let Err(e) = app_handle.opener().open_url(url.as_str(), None::<&str>) {
                log::error!("Failed to open external URL in system browser: {e}");
            }
            // Never let an external origin load inside the app webview.
            false
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Url {
        Url::parse("http://127.0.0.1:8082").unwrap()
    }

    #[test]
    fn agent_windows_accept_only_same_origin_workspace_destinations() {
        let frontend = origin().join("init?tauri=1").unwrap();
        for path in [
            "/ai-agent/personalization",
            "/ai-agent/skills",
            "/system/ai-model",
            "/schedules?resume_conversation=example&resume_revision=2",
            "/schedules?kind=conversation_resume",
            "/desk/device/id%2F1/browser-setup",
            "/console/ai-agent/skills",
        ] {
            assert!(
                is_agent_page(&frontend.join(path).unwrap(), &frontend),
                "{path}"
            );
        }
        for path in [
            "/desk/device//browser-setup",
            "/desk/device/a/b/browser-setup",
            "/unrelated/ai-agent/skills",
            "/private-screen",
            "/ai-agent/history",
            "/api/my/ai-agent-session",
            "about:blank",
            "https://127.0.0.1:8082/ai-agent/skills",
            "http://127.0.0.1:5173/ai-agent/skills",
            "http://example.com:8082/schedules",
            "http://user@127.0.0.1:8082/schedules",
        ] {
            assert!(
                !is_agent_page(&frontend.join(path).unwrap(), &frontend),
                "{path}"
            );
        }
    }

    #[test]
    fn external_https_manager_is_external() {
        assert!(is_external_navigation(
            &Url::parse("https://lcxbox.app").unwrap(),
            &origin(),
        ));
    }

    #[test]
    fn same_origin_with_path_and_query_is_internal() {
        assert!(!is_external_navigation(
            &Url::parse("http://127.0.0.1:8082/init?tauri=1").unwrap(),
            &origin(),
        ));
    }

    #[test]
    fn different_port_is_external() {
        assert!(is_external_navigation(
            &Url::parse("http://127.0.0.1:5174/").unwrap(),
            &origin(),
        ));
    }

    #[test]
    fn different_host_is_external() {
        assert!(is_external_navigation(
            &Url::parse("http://example.com:8082/").unwrap(),
            &origin(),
        ));
    }

    #[test]
    fn scheme_upgrade_same_host_is_external() {
        // http frontend vs https same host:port differs in scheme → external.
        assert!(is_external_navigation(
            &Url::parse("https://127.0.0.1:8082/").unwrap(),
            &origin(),
        ));
    }

    #[test]
    fn non_http_scheme_is_not_external() {
        // about:blank / data: URLs must not be hijacked to the OS browser.
        assert!(!is_external_navigation(
            &Url::parse("about:blank").unwrap(),
            &origin(),
        ));
        assert!(!is_external_navigation(
            &Url::parse("data:text/html,hi").unwrap(),
            &origin(),
        ));
    }
}
