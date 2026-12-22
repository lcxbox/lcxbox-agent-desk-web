//! Platform selection stays outside the shared UI observation flow.
use super::{
    AgentError, CollectedUiTree, ComputerUseAdapterKind, ObservedApplication, ResolvedObject,
    UiInspectParams,
};
use desk_agent_protocol::computer_use::ApplicationState;

#[cfg(windows)]
#[path = "ui_platform/windows.rs"]
mod implementation;
#[cfg(target_os = "macos")]
#[path = "ui_platform/macos.rs"]
mod implementation;
#[cfg(target_os = "linux")]
#[path = "ui_platform/linux.rs"]
mod implementation;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
#[path = "ui_platform/unsupported.rs"]
mod implementation;

pub(super) use implementation::*;

pub(super) fn collect(
    application: &ObservedApplication,
    params: &UiInspectParams,
    selection: Option<&str>,
    matcher: super::UiMatcher,
    tuning: desk_ipc_protocol::message::UiAncestorTuning,
) -> Result<
    (
        CollectedUiTree,
        ComputerUseAdapterKind,
        &'static str,
        &'static str,
    ),
    AgentError,
> {
    let (kind, version) = adapter();
    let mut tree = implementation::collect(application, params, selection, matcher, tuning)?;
    // The broker may fold a collection whose focused child was visited here.
    if params.overview
        && params.wait.is_none()
        && !params.element_only
        && !params.focused_only
        && params
            .query
            .as_ref()
            .is_none_or(|query| !query.has_filters())
        && tree.focus_node.is_none()
    {
        let mut focused = tree
            .nodes
            .iter()
            .filter(|n| n.focused == Some(true) && !n.is_protected);
        if let Some(node) = focused.next()
            && focused.next().is_none()
            && node.parent_index.is_some()
        {
            tree.focus_node = Some(Box::new(node.clone()));
        }
    }
    Ok((tree, kind, version, version))
}
