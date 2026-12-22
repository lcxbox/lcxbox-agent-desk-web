use super::*;
use crate::worker::agent::macos_accessibility_observer as native;

pub(in crate::worker::agent::computer_use_broker) use native::{process_matches, window_closed};

pub(super) fn collect(
    application: &ObservedApplication,
    params: &UiInspectParams,
    selection: Option<&str>,
    matcher: super::super::UiMatcher,
    tuning: desk_ipc_protocol::message::UiAncestorTuning,
) -> Result<CollectedUiTree, AgentError> {
    native::collect_application_with_params(
        application.process_id,
        &application.image_path,
        application.scoped_window_id,
        params,
        selection,
        matcher,
        tuning,
    )
}

pub(crate) fn is_window(node: &super::super::CollectedUiNode) -> bool {
    node.role == "AXWindow" || node.role.starts_with("AXWindow/")
}

pub(crate) fn adapter() -> (ComputerUseAdapterKind, &'static str) {
    (
        ComputerUseAdapterKind::MacosAccessibility,
        desk_diagnose_core::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION,
    )
}

pub(crate) fn running_applications() -> Result<(Vec<ObservedApplication>, bool), AgentError> {
    native::running_applications().map(|apps| (apps, false))
}

pub(crate) fn application_display_metadata(pid: u32) -> Option<(String, ApplicationState)> {
    native::application_display_metadata(pid)
}

pub(crate) fn selected_application(
    target: Option<&ResolvedObject>,
) -> Result<Option<ObservedApplication>, AgentError> {
    match target {
        Some(ResolvedObject::Application {
            process_id,
            scoped_window_id,
            ..
        })
        | Some(ResolvedObject::Window {
            process_id,
            scoped_window_id,
            ..
        })
        | Some(ResolvedObject::UiElement {
            process_id,
            scoped_window_id,
            ..
        }) => native::application_by_pid_scoped(*process_id, *scoped_window_id).map(Some),
        _ => Ok(None),
    }
}

pub(crate) fn validate_lifetime(application: &ObservedApplication) -> Result<(), AgentError> {
    let current =
        native::application_by_pid_scoped(application.process_id, application.scoped_window_id)?;
    if current.process_started_at != application.process_started_at
        || current.scoped_window_id != application.scoped_window_id
    {
        return Err(super::super::error(
            desk_agent_protocol::AgentErrorKind::SessionUnavailable,
            "the selected application restarted during inspection",
            true,
        ));
    }
    Ok(())
}

pub(crate) fn window_capture_target(
    pid: u32,
    path: &str,
    scoped_window_id: Option<u32>,
    fingerprint: &str,
) -> Result<crate::worker::agent::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    native::resolve_window_capture_target_scoped(pid, path, scoped_window_id, fingerprint, true)
}

pub(crate) fn window_capture_target_post_capture(
    pid: u32,
    path: &str,
    scoped_window_id: Option<u32>,
    fingerprint: &str,
) -> Result<crate::worker::agent::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    native::resolve_window_capture_target_scoped(pid, path, scoped_window_id, fingerprint, false)
}
