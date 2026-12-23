//! Bounded Windows UI Automation projection and semantic actions.
//!
//! Every action rechecks the selected process and resolves a retained native
//! element bound to that process lifetime. Password controls fail closed;
//! typed UIA actions compare current properties on the same retained element.

mod application;
mod controls;
mod protection;
mod scroll;
mod window_capture;
pub(super) use window_capture::resolve_window_capture_target;
#[cfg(test)]
mod owned_window_tests;

pub(super) use application::{
    application_by_process, application_by_window, application_for_element,
    resolve_foreground_application, running_applications,
};

use desk_agent_protocol::computer_use::{ComputerUseAdapterKind, UiEnabledState, UiInspectScope};
use std::time::{Duration, Instant};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL};

use super::native_ui_identity::{IdentityStore, NativeElement, check_mutation};
use super::ui_ancestors::{
    AncestorKind, FocusCandidate, Path as AncestorPath, PathPolicy, UiAncestorTuning,
    estimated_node_bytes,
};
use super::ui_readback::{AppliedUiAction, ReadbackBudget};
use desk_agent_protocol::computer_use::{UiSemanticAction, UiSemanticActionKind, UiTextSelection};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::application_batch::UiCheckState;
use std::cell::RefCell;
use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern, IUIAutomationRangeValuePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, ToggleState, ToggleState_Off, ToggleState_On,
    UIA_DataGridControlTypeId, UIA_InvokePatternId, UIA_ListControlTypeId,
    UIA_SelectionItemPatternId, UIA_TableControlTypeId, UIA_TogglePatternId, UIA_TreeControlTypeId,
    UIA_ValuePatternId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{BSTR, PWSTR};

const HARD_DEADLINE: Duration = Duration::from_secs(2);
const MAX_STRING_BYTES: usize = 16 * 1024;
const OBJECT_REF_BUDGET: usize = 160;
const ACTION_MAX_DEPTH: u16 = 16;
const ACTION_MAX_NODES: usize = 1_024;

use super::computer_use_broker::{CollectedUiNode, CollectedUiTree};

struct ComGuard;

fn observation_client() -> Result<IUIAutomation2, AgentError> {
    let client: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(|_| failure("Windows UI Automation is unavailable", true))?;
    // Retained elements use the focus policy of the client that discovered them.
    unsafe { client.SetAutoSetFocus(false) }
        .map_err(|_| failure("cannot disable implicit UI Automation focus", true))?;
    Ok(client)
}

impl ComGuard {
    fn initialize() -> Result<Self, AgentError> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|_| failure("Windows UI Automation COM initialization failed", true))?;
        Ok(Self)
    }
}

struct LocatedElement {
    // COM interface fields must be dropped before the apartment guard.
    element: IUIAutomationElement,
    automation: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    window_handle: isize,
    root_id: Vec<u8>,
    _com: ComGuard,
}

#[derive(Clone, Debug)]
pub(super) struct WindowsForegroundApplication {
    pub(super) window_handle: isize,
    pub(super) process_id: u32,
    pub(super) image_path: String,
    pub(super) process_started_at: u64,
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct WalkConfig<'a> {
    path: PathPolicy,
    focus_id: Option<&'a [u8]>,
    window: &'a WindowsForegroundApplication,
    root_id: &'a [u8],
    boundary: &'a [u8],
    automation: &'a IUIAutomation,
    selection: Option<&'a str>,
    matcher: &'a super::computer_use_broker::UiMatcher,
    query: Option<&'a desk_agent_protocol::computer_use::UiInspectQuery>,
    focused_only: bool,
    element_only: bool,
    scope: UiInspectScope,
    walker: &'a IUIAutomationTreeWalker,
    max_depth: u16,
    max_nodes: usize,
    max_bytes: usize,
    deadline: Instant,
}

#[derive(Default)]
struct WalkState {
    focus: FocusCandidate,
    incomplete: bool,
    found_target: bool,
    visited: usize,
    read_bytes: usize,
    encoded_bytes: usize,
    truncated: bool,
}

const MAX_VISITS: usize = 4096;

fn in_window(element: &IUIAutomationElement, window_handle: isize) -> bool {
    unsafe { element.CurrentNativeWindowHandle() }
        .is_ok_and(|hwnd| belongs_to_window(hwnd, window_handle))
}

fn belongs_to_window(hwnd: windows::Win32::Foundation::HWND, window_handle: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
    hwnd.0.is_null() || unsafe { GetAncestor(hwnd, GA_ROOT) }.0 as isize == window_handle
}

fn logical_root(
    root: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    window: &WindowsForegroundApplication,
    deadline: Instant,
    visited: &mut usize,
    max_visits: usize,
) -> Option<IUIAutomationElement> {
    let mut logical = root.clone();
    let current = application::window_application(window.window_handle, |_, host| {
        let (pid, selected) =
            application::hosted_root(root, walker, host, deadline, visited, max_visits)?;
        logical = selected;
        Ok(pid)
    })
    .ok()?;
    (current.process_id == window.process_id
        && current.process_started_at == window.process_started_at
        && path_eq(&current.image_path, &window.image_path))
    .then_some(logical)
}

impl WalkState {
    fn exhausted(&self, max_nodes: usize, max_bytes: usize, deadline: Instant) -> bool {
        self.visited >= MAX_VISITS
            || Instant::now() >= deadline
            || (super::native_ui_identity::sample_deadline().is_some()
                && (self.visited >= max_nodes || self.read_bytes >= max_bytes || self.truncated))
    }

    fn finish(self, nodes: Vec<CollectedUiNode>) -> CollectedUiTree {
        CollectedUiTree {
            application_state: None,
            focus_node: self.focus.finish(),
            nodes,
            visited: self.visited as u32,
            read_bytes: self.read_bytes as u32,
            truncated: self.truncated || self.incomplete,
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
fn collect_foreground_selection_inner(
    selected_application: Option<&WindowsForegroundApplication>,
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
    selection: Option<&str>,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    element_only: bool,
    matcher: &super::computer_use_broker::UiMatcher,
    focused_only: bool,
    path: PathPolicy,
) -> Result<CollectedUiTree, AgentError> {
    let _com = ComGuard::initialize()?;
    let foreground = match selected_application {
        Some(application) => {
            let current = if application.window_handle == 0 {
                application_by_process(application.process_id)?
            } else {
                application_by_window(application.window_handle)?
            };
            if current.process_id != application.process_id
                || current.process_started_at != application.process_started_at
                || !path_eq(&current.image_path, &application.image_path)
            {
                return Err(failure(
                    "the selected application changed during UI inspection",
                    false,
                ));
            }
            current
        }
        None => resolve_foreground_application()?,
    };
    if foreground.process_id != expected_process_id
        || !path_eq(&foreground.image_path, expected_image_path)
    {
        return Err(failure(
            "the foreground application changed during UI inspection",
            true,
        ));
    }

    let automation = observation_client()?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|_| failure("cannot create a UI Automation tree walker", true))?;
    let sampling = super::native_ui_identity::sample_deadline().is_some();
    // A retained exact target is already scoped to one window. Sampling continues
    // to charge the original traversal under its cumulative wait budget.
    let exact = if !sampling
        && let Some(id) = query.and_then(|q| q.element_id.as_deref())
        && (!element_only || selection != Some(id))
    {
        let target = application::resolve_element_window(
            &automation,
            expected_process_id,
            expected_image_path,
            id,
        )?;
        if target.application.process_started_at != foreground.process_started_at
            || (foreground.window_handle != 0
                && target.application.window_handle != foreground.window_handle)
        {
            return Err(failure(
                "the target is outside the selected UI window",
                false,
            ));
        }
        Some(target)
    } else {
        None
    };
    let (windows, enumeration_truncated) = if let Some(target) = &exact {
        (vec![target.application.clone()], false)
    } else if foreground.window_handle == 0 && selection.is_none() {
        let (windows, truncated) = running_applications()?;
        (
            windows
                .into_iter()
                .filter(|window| {
                    window.process_id == expected_process_id
                        && window.process_started_at == foreground.process_started_at
                        && path_eq(&window.image_path, expected_image_path)
                })
                .collect::<Vec<_>>(),
            truncated,
        )
    } else {
        (vec![foreground.clone()], false)
    };
    let deadline = super::native_ui_identity::sample_deadline()
        .unwrap_or_else(|| Instant::now() + HARD_DEADLINE);
    let focus = (focused_only
        || (path.attach_focus
            && query.is_some_and(|q| q.has_filters())
            && scope != UiInspectScope::Menus))
        .then(|| {
            let element = unsafe { automation.GetFocusedElement() }.ok()?;
            let hwnd = application::element_window(&element, &walker).ok()?;
            Some((hwnd, element))
        })
        .flatten();
    let mut state = WalkState {
        incomplete: enumeration_truncated,
        ..Default::default()
    };
    let mut nodes = Vec::new();
    let max_nodes = max_nodes as usize;
    let max_bytes = max_bytes as usize;
    for window in windows {
        let focused = focus
            .as_ref()
            .filter(|(hwnd, _)| *hwnd == window.window_handle)
            .map(|(_, element)| element);
        if focused_only && focused.is_none() {
            continue;
        }
        if nodes.len() >= max_nodes || state.exhausted(max_nodes, max_bytes, deadline) {
            state.truncated = true;
            break;
        }
        let (root, root_id, boundary) = if let Some(id) = selection {
            let retained =
                retained_identity(id, expected_process_id, foreground.process_started_at)?;
            if retained.window_handle != window.window_handle
                || application::element_window(&retained.element, &walker)? != window.window_handle
                || runtime_key(&retained.element)? != retained.runtime_id
            {
                return Err(failure(
                    "the selected UI element changed windows or identity",
                    false,
                ));
            }
            (retained.element, retained.root_id, retained.runtime_id)
        } else if let Some(target) = &exact {
            let root_id = target.selected.root_id.clone();
            (target.native_root.clone(), root_id.clone(), root_id)
        } else {
            let root = unsafe {
                automation.ElementFromHandle(windows::Win32::Foundation::HWND(
                    window.window_handle as *mut std::ffi::c_void,
                ))
            }
            .map_err(|_| failure("the selected window has no UI Automation root", true))?;
            let before = state.visited;
            let mut limit = (before + ACTION_MAX_NODES).min(MAX_VISITS);
            if sampling {
                limit = limit
                    .min(max_nodes)
                    .min(before + max_bytes.saturating_sub(state.read_bytes) / 4);
            }
            let root = logical_root(&root, &walker, &window, deadline, &mut state.visited, limit);
            if sampling {
                state.read_bytes += 4 * (state.visited - before);
            }
            let Some(root) = root else {
                if state.visited >= limit || Instant::now() >= deadline {
                    state.truncated = true;
                    break;
                }
                return Err(failure(
                    "the selected window has no application root",
                    false,
                ));
            };
            let key = match runtime_key(&root) {
                Ok(key) => key,
                Err(_) if foreground.window_handle == 0 => {
                    state.incomplete = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            (root, key.clone(), key)
        };
        let focus_id = focused.and_then(|element| runtime_key(element).ok());
        let config = WalkConfig {
            path,
            focus_id: focus_id.as_deref(),
            window: &window,
            root_id: &root_id,
            boundary: &boundary,
            automation: &automation,
            matcher,
            selection,
            query,
            focused_only,
            element_only,
            scope,
            walker: &walker,
            max_depth,
            max_nodes,
            max_bytes,
            deadline,
        };
        if let Some(target) = &exact {
            observe_exact(&target.selected, &root, &config, &mut state, &mut nodes)?;
            break;
        }
        if focused_only {
            if let Some(target) = focused {
                observe_focus(target, &config, &mut state, &mut nodes)?;
            }
            break;
        }
        walk(
            root,
            None,
            &AncestorPath::default(),
            0,
            false,
            &config,
            &mut state,
            &mut nodes,
        )?;
        if state.found_target {
            break;
        }
    }
    if !focused_only && element_only && !state.found_target && !(state.truncated && sampling) {
        return Err(failure(
            "selected UI root was not found within the bounded search",
            true,
        ));
    }
    Ok(state.finish(nodes))
}

fn observe_focus(
    target: &IUIAutomationElement,
    config: &WalkConfig<'_>,
    state: &mut WalkState,
    nodes: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    state.visited += 1;
    let Some(key) = config.focus_id else {
        state.incomplete = true;
        return Ok(());
    };
    let Some(parents) = scoped_parents(target, config, config.boundary) else {
        return Ok(());
    };
    let menu = unsafe { target.CurrentControlType() }.is_ok_and(is_menu_control);
    if config.scope != UiInspectScope::All && (config.scope == UiInspectScope::Menus) != menu {
        return Ok(());
    }
    observe_single(target, key, parents, config, state, nodes)
}

fn observe_exact(
    target: &RetainedUiaElement,
    root: &IUIAutomationElement,
    config: &WalkConfig<'_>,
    state: &mut WalkState,
    nodes: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    if target.root_id != config.root_id {
        return Err(failure("the selected UI root changed", false));
    }
    let mut parents = scoped_chain(
        &target.element, config, config.boundary, config.max_depth, u32::from(config.max_depth),
    ).ok_or_else(|| failure("the control is outside the selected subtree or max_depth; inspect its nearest known parent", false))?;
    state.found_target = true;
    state.visited += 1;
    // A menu item can be nested below a menu control with a different role.
    let menu = std::iter::once(&target.element)
        .chain(&parents)
        .chain(std::iter::once(root))
        .any(|element| unsafe { element.CurrentControlType() }.is_ok_and(is_menu_control));
    if config.scope != UiInspectScope::All && (config.scope == UiInspectScope::Menus) != menu {
        return Ok(());
    }
    parents.truncate(config.path.tuning.max_ancestor_depth as usize);
    observe_single(
        &target.element,
        &target.runtime_id,
        parents,
        config,
        state,
        nodes,
    )
}

fn observe_single(
    target: &IUIAutomationElement,
    key: &[u8],
    parents: Vec<IUIAutomationElement>,
    config: &WalkConfig<'_>,
    state: &mut WalkState,
    nodes: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    let identity = element_identity(target, key.to_vec(), config)?;
    let (ancestors, containers) =
        parent_path(parents, config).project(config.path.tuning, |id| Some(id.clone()));
    let (mut node, short, patterns) = read_node(
        target,
        identity,
        None,
        ancestors,
        config,
        key == config.root_id,
    );
    node.ancestors = containers;
    if super::computer_use_broker::ui_query_matches(config.matcher, config.query, &node) {
        patterns.observe(target, &mut node, config);
        state.truncated |= short;
        if estimated_node_bytes(&mut node, config.max_bytes).saturating_add(OBJECT_REF_BUDGET)
            <= config.max_bytes
        {
            nodes.push(node);
        } else {
            state.truncated = true;
        }
    }
    Ok(())
}

pub(super) fn collect_application_selection(
    application: &super::computer_use_broker::ObservedApplication,
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    selection: Option<&str>,
    matcher: super::computer_use_broker::UiMatcher,
    tuning: UiAncestorTuning,
) -> Result<CollectedUiTree, AgentError> {
    let application = WindowsForegroundApplication {
        window_handle: application.window_handle,
        process_id: application.process_id,
        image_path: application.image_path.clone(),
        process_started_at: application
            .process_started_at
            .ok_or_else(|| failure("the selected application has no process lifetime", false))?,
    };
    let params = params.clone();
    let selection = selection.map(str::to_owned);
    super::native_ui_identity::run(move || {
        let result = collect_foreground_selection_inner(
            Some(&application),
            application.process_id,
            &application.image_path,
            params.max_depth,
            params.max_nodes,
            params.max_bytes,
            params.scope,
            selection.as_deref(),
            params.query.as_ref(),
            params.element_only,
            &matcher,
            params.focused_only,
            PathPolicy::for_read(&params, tuning),
        )?;
        if process_start(application.process_id) != Some(application.process_started_at) {
            return Err(failure(
                "the selected application restarted during UI inspection",
                false,
            ));
        }
        Ok(result)
    })
}

pub(super) fn foreground_contains_protected_control(
    expected_process_id: u32,
    expected_image_path: &str,
) -> Result<bool, AgentError> {
    protection::foreground(expected_process_id, expected_image_path)
}

pub(super) fn preflight_action(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<(), AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    let action = action.clone();
    super::native_ui_identity::run(move || {
        preflight_action_inner(
            expected_process_id,
            &expected_image_path,
            &target_fingerprint,
            &action,
        )
    })
}

fn preflight_action_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<(), AgentError> {
    let target =
        locate_action_target(expected_process_id, expected_image_path, target_fingerprint)?;
    prepare_action(&target, action).map(drop)
}

pub(super) fn apply_action(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
    budget: &mut ReadbackBudget,
) -> Result<AppliedUiAction, (AgentError, bool)> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    let action = action.clone();
    budget
        .run(move |budget| {
            apply_action_inner(
                expected_process_id,
                &expected_image_path,
                &target_fingerprint,
                &action,
                budget,
            )
        })
        .map_err(|error| (error, false))?
}

fn apply_action_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
    budget: &mut ReadbackBudget,
) -> Result<AppliedUiAction, (AgentError, bool)> {
    let before = |error| (error, false);
    let after = |error| (error, true);
    let target = locate_action_target(expected_process_id, expected_image_path, target_fingerprint)
        .map_err(before)?;
    let prepared = prepare_action(&target, action).map_err(before)?;
    let confirm_identity = || {
        let current =
            application_for_element(expected_process_id, expected_image_path, target_fingerprint)?;
        if current.window_handle != target.window_handle {
            return Err(action_failure(
                "the UI Automation target moved to another window",
            ));
        }
        Ok(())
    };
    let mut submitted = |read: &mut dyn FnMut() -> Option<bool>| {
        let check = budget
            .verify_sync(|| {
                confirm_identity()?;
                let observed = guarded_control_read(&target, &mut *read)?;
                confirm_identity()?;
                Ok(observed)
            })
            .map_err(after)?;
        Ok(AppliedUiAction { check: Some(check) })
    };
    if application::element_window(&target.element, &target.walker).map_err(before)?
        != target.window_handle
    {
        return Err(before(action_failure(
            "the UI Automation target moved to another window",
        )));
    }
    check_mutation().map_err(before)?;
    match prepared {
        PreparedAction::Invoke(pattern) => {
            unsafe { pattern.Invoke() }.map_err(|_| {
                after(action_failure(
                    "the UI Automation invoke action was rejected by the target",
                ))
            })?;
            Ok(AppliedUiAction::accepted())
        }
        PreparedAction::Toggle(pattern, desired) => {
            unsafe { pattern.Toggle() }.map_err(|_| {
                after(action_failure(
                    "the UI Automation toggle action was rejected by the target",
                ))
            })?;
            submitted(&mut || {
                unsafe { pattern.CurrentToggleState() }
                    .ok()
                    .and_then(toggle_state)
                    .map(|value| value == desired)
            })
        }
        PreparedAction::AlreadySatisfied => {
            confirm_identity().map_err(before)?;
            check_mutation().map_err(before)?;
            Ok(AppliedUiAction {
                check: Some(UiCheckState::AlreadySatisfied),
            })
        }
        PreparedAction::Select(pattern) => {
            unsafe { pattern.Select() }.map_err(|_| {
                after(action_failure(
                    "the UI Automation selection action was rejected by the target",
                ))
            })?;
            submitted(&mut || {
                unsafe { pattern.CurrentIsSelected() }
                    .ok()
                    .map(|value| value.as_bool())
            })
        }
        PreparedAction::SetRangeValue(pattern, expected) => {
            unsafe { pattern.SetValue(expected) }.map_err(|_| {
                after(action_failure(
                    "the UI Automation numeric value was rejected by the target",
                ))
            })?;
            submitted(&mut || {
                controls::range_matches(unsafe { pattern.CurrentValue() }.ok()?, expected)
            })
        }
        PreparedAction::SetExpanded(pattern, desired) => {
            unsafe {
                if desired {
                    pattern.Expand()
                } else {
                    pattern.Collapse()
                }
            }
            .map_err(|_| {
                after(action_failure(
                    "the UI Automation expansion change was rejected by the target",
                ))
            })?;
            submitted(&mut || controls::expansion_matches(controls::expansion(&pattern)?, desired))
        }
        PreparedAction::SetValue(pattern, expected) => {
            unsafe { pattern.SetValue(&expected) }.map_err(|_| {
                after(action_failure(
                    "the UI Automation value action was rejected by the target",
                ))
            })?;
            submitted(&mut || {
                unsafe { pattern.CurrentValue() }
                    .ok()
                    .map(|value| value_matches(&value, &expected))
            })
        }
        PreparedAction::Focus => {
            unsafe { target.element.SetFocus() }.map_err(|_| {
                after(action_failure(
                    "the UI Automation focus action was rejected by the target",
                ))
            })?;
            submitted(&mut || {
                // Ignore UIA's default false when a provider omits the focus property.
                use windows::Win32::UI::Accessibility::UIA_HasKeyboardFocusPropertyId;
                let current = unsafe {
                    target
                        .element
                        .GetCurrentPropertyValueEx(UIA_HasKeyboardFocusPropertyId, true)
                }
                .ok()?;
                bool::try_from(&current).ok()
            })
        }
        PreparedAction::Scroll(scroll) => {
            scroll.apply().map_err(after)?;
            Ok(AppliedUiAction::accepted())
        }
    }
}

fn value_matches(actual: &BSTR, expected: &BSTR) -> bool {
    actual[..] == expected[..]
}

fn classify_enabled(value: &VARIANT, not_supported: impl FnOnce() -> bool) -> UiEnabledState {
    if value.vt() == VT_BOOL {
        bool::try_from(value).map_or(UiEnabledState::Unknown, UiEnabledState::from_bool)
    } else if not_supported() {
        UiEnabledState::Unsupported
    } else {
        UiEnabledState::Unknown
    }
}

fn native_enabled(element: &IUIAutomationElement, automation: &IUIAutomation) -> UiEnabledState {
    use windows::Win32::UI::Accessibility::UIA_IsEnabledPropertyId;
    let Ok(value) = (unsafe { element.GetCurrentPropertyValueEx(UIA_IsEnabledPropertyId, true) })
    else {
        return UiEnabledState::Unknown;
    };
    classify_enabled(&value, || {
        unsafe { automation.CheckNotSupported(&value) }.is_ok_and(|v| v.as_bool())
    })
}

// Actions check the ancestor chain even for explicitly enabled controls.
// Unsupported means no ancestor vetoed the target's own state.
fn inherited_enabled(mut next: impl FnMut() -> Option<(UiEnabledState, bool)>) -> UiEnabledState {
    use UiEnabledState::*;
    for _ in 0..64 {
        match next() {
            Some((Disabled, _)) => return Disabled,
            None | Some((Unknown, _)) => return Unknown,
            Some((_, true)) => return Unsupported,
            Some((_, false)) => {}
        }
    }
    Unknown
}

fn effective_enabled(
    element: &IUIAutomationElement,
    automation: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    window: isize,
    root_id: &[u8],
    deadline: Instant,
    state: UiEnabledState,
) -> UiEnabledState {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    // A provider may report an enabled child even while its host is disabled.
    if !unsafe { IsWindowEnabled(windows::Win32::Foundation::HWND(window as *mut _)) }.as_bool() {
        return UiEnabledState::Disabled;
    }
    if matches!(state, UiEnabledState::Disabled | UiEnabledState::Unknown) {
        return state;
    }
    let mut current = element.clone();
    let mut first = true;
    let inherited = inherited_enabled(|| {
        if Instant::now() >= deadline {
            return None;
        }
        let enabled = if first {
            first = false;
            state
        } else {
            current = unsafe { walker.GetParentElement(&current) }.ok()?;
            let hwnd = unsafe { current.CurrentNativeWindowHandle() }.ok()?;
            if !belongs_to_window(hwnd, window) {
                return None;
            }
            if !hwnd.0.is_null() && !unsafe { IsWindowEnabled(hwnd) }.as_bool() {
                return Some((UiEnabledState::Disabled, false));
            }
            native_enabled(&current, automation)
        };
        let root_reached = runtime_id(&current).ok()?.as_deref() == Some(root_id);
        Some((enabled, root_reached))
    });
    if inherited == UiEnabledState::Unsupported {
        state
    } else {
        inherited
    }
}

impl LocatedElement {
    fn check_enabled(&self) -> Result<(), AgentError> {
        effective_enabled(
            &self.element,
            &self.automation,
            &self.walker,
            self.window_handle,
            &self.root_id,
            Instant::now() + HARD_DEADLINE,
            native_enabled(&self.element, &self.automation),
        )
        .check_action(Some(ComputerUseAdapterKind::WindowsUia), false, true)
        .map_err(|reason| failure_with_kind(AgentErrorKind::InvalidInput, reason, false))
    }
}

fn guarded_control_read<T>(
    target: &LocatedElement,
    read: impl FnOnce() -> Option<T>,
) -> Result<Option<T>, AgentError> {
    check_mutation()?;
    if !unsafe { target.element.CurrentIsPassword() }.is_ok_and(|value| !value.as_bool())
        || target.check_enabled().is_err()
    {
        return Ok(None);
    }
    check_mutation()?;
    let result = read();
    check_mutation()?;
    Ok(result)
}

fn locate_action_target(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
) -> Result<LocatedElement, AgentError> {
    let com = ComGuard::initialize()?;
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|_| failure("Windows UI Automation is unavailable", true))?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|_| failure("cannot create a UI Automation tree walker", true))?;
    let target = application::resolve_element_window(
        &automation,
        expected_process_id,
        expected_image_path,
        target_fingerprint,
    )?;
    Ok(LocatedElement {
        element: target.selected.element,
        root_id: target.selected.root_id,
        automation,
        walker,
        window_handle: target.application.window_handle,
        _com: com,
    })
}

enum PreparedAction {
    Invoke(IUIAutomationInvokePattern),
    Toggle(IUIAutomationTogglePattern, bool),
    AlreadySatisfied,
    Select(IUIAutomationSelectionItemPattern),
    SetValue(IUIAutomationValuePattern, BSTR),
    SetRangeValue(IUIAutomationRangeValuePattern, f64),
    SetExpanded(IUIAutomationExpandCollapsePattern, bool),
    Focus,
    Scroll(scroll::PreparedScroll),
}

fn prepare_action(
    target: &LocatedElement,
    action: &UiSemanticAction,
) -> Result<PreparedAction, AgentError> {
    let element = &target.element;
    let is_password = unsafe { element.CurrentIsPassword() }
        .map(|value| value.as_bool())
        .unwrap_or(true);
    if is_password {
        return Err(failure_with_kind(
            AgentErrorKind::PermissionDenied,
            "password UI Automation controls cannot receive semantic actions",
            false,
        ));
    }
    target.check_enabled()?;
    match action {
        UiSemanticAction::Invoke => invoke_pattern(element).map(PreparedAction::Invoke),
        UiSemanticAction::Toggle { desired } => {
            let pattern = toggle_pattern(element)?;
            let state =
                guarded_control_read(target, || unsafe { pattern.CurrentToggleState() }.ok())?
                    .ok_or_else(|| action_failure("cannot read the UI Automation toggle state"))?;
            let current = toggle_state(state).ok_or_else(|| {
                unsupported("the UI Automation toggle has an indeterminate or unknown state")
            })?;
            Ok(if current == *desired {
                PreparedAction::AlreadySatisfied
            } else {
                PreparedAction::Toggle(pattern, *desired)
            })
        }
        UiSemanticAction::Select => selection_pattern(element).map(PreparedAction::Select),
        UiSemanticAction::SetRangeValue { value } => controls::prepare_range(target, *value),
        UiSemanticAction::SetExpanded { desired } => controls::prepare_expansion(target, *desired),
        UiSemanticAction::SetValue { value } => {
            if controls::range_pattern(element).is_some() {
                return Err(unsupported(
                    "Use set_range_value for a numeric control, even when it also displays text",
                ));
            }
            if value.len() > MAX_STRING_BYTES {
                return Err(failure_with_kind(
                    AgentErrorKind::OutputLimitExceeded,
                    "the UI Automation value exceeds its bounded action ceiling",
                    false,
                ));
            }
            let pattern = value_pattern(element)?;
            if unsafe { pattern.CurrentIsReadOnly() }
                .map(|value| value.as_bool())
                .unwrap_or(true)
            {
                Err(unsupported("the UI Automation value target is read-only"))
            } else {
                Ok(PreparedAction::SetValue(pattern, BSTR::from(value)))
            }
        }
        UiSemanticAction::Focus => {
            if unsafe { element.CurrentIsKeyboardFocusable() }
                .map(|value| value.as_bool())
                .unwrap_or(false)
            {
                Ok(PreparedAction::Focus)
            } else {
                Err(unsupported(
                    "the UI Automation target cannot receive keyboard focus",
                ))
            }
        }
        UiSemanticAction::Scroll {
            horizontal,
            vertical,
        } => scroll::prepare(element, *horizontal, *vertical).map(PreparedAction::Scroll),
    }
}

fn invoke_pattern(
    element: &IUIAutomationElement,
) -> Result<IUIAutomationInvokePattern, AgentError> {
    unsafe { element.GetCurrentPatternAs(UIA_InvokePatternId) }
        .map_err(|_| unsupported("the UI Automation target does not support invoke"))
}

fn toggle_pattern(
    element: &IUIAutomationElement,
) -> Result<IUIAutomationTogglePattern, AgentError> {
    unsafe { element.GetCurrentPatternAs(UIA_TogglePatternId) }
        .map_err(|_| unsupported("the UI Automation target does not support toggle"))
}

fn selection_pattern(
    element: &IUIAutomationElement,
) -> Result<IUIAutomationSelectionItemPattern, AgentError> {
    unsafe { element.GetCurrentPatternAs(UIA_SelectionItemPatternId) }
        .map_err(|_| unsupported("the UI Automation target does not support selection"))
}

fn value_pattern(element: &IUIAutomationElement) -> Result<IUIAutomationValuePattern, AgentError> {
    unsafe { element.GetCurrentPatternAs(UIA_ValuePatternId) }
        .map_err(|_| unsupported("the UI Automation target does not support value updates"))
}

fn toggle_state(state: ToggleState) -> Option<bool> {
    if state == ToggleState_Off {
        Some(false)
    } else if state == ToggleState_On {
        Some(true)
    } else {
        None
    }
}

fn is_menu_control(kind: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID) -> bool {
    use windows::Win32::UI::Accessibility::{
        UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    };
    kind == UIA_MenuControlTypeId
        || kind == UIA_MenuBarControlTypeId
        || kind == UIA_MenuItemControlTypeId
}

fn element_identity(
    element: &IUIAutomationElement,
    key: Vec<u8>,
    config: &WalkConfig<'_>,
) -> Result<String, AgentError> {
    let window = config.window;
    let is_root = key == config.root_id;
    let mut scoped = window.window_handle.to_le_bytes().to_vec();
    scoped.extend_from_slice(&key);
    IDENTITIES.with(|store| {
        let mut store = store.borrow_mut();
        let id = store.identify(
            window.process_id,
            window.process_started_at,
            scoped,
            RetainedUiaElement {
                element: element.clone(),
                runtime_id: key,
                window_handle: window.window_handle,
                root_id: config.root_id.to_vec(),
            },
        )?;
        if is_root && super::native_ui_identity::sample_deadline().is_none() {
            store.bind_window(&id, || {
                let handle = windows::Win32::Foundation::HWND(window.window_handle as *mut _);
                let mut owner = 0;
                unsafe { GetWindowThreadProcessId(handle, Some(&mut owner)) };
                (owner == window.process_id).then_some(window.window_handle)
            });
        }
        Ok(id)
    })
}

fn container_kind(control_type: i32) -> Option<AncestorKind> {
    use windows::Win32::UI::Accessibility::{UIA_GroupControlTypeId, UIA_PaneControlTypeId};
    if control_type == UIA_WindowControlTypeId.0 {
        Some(AncestorKind::Boundary)
    } else if [
        UIA_DataGridControlTypeId.0,
        UIA_ListControlTypeId.0,
        UIA_TableControlTypeId.0,
        UIA_TreeControlTypeId.0,
    ]
    .contains(&control_type)
    {
        Some(AncestorKind::Collection)
    } else if [UIA_GroupControlTypeId.0, UIA_PaneControlTypeId.0].contains(&control_type) {
        Some(AncestorKind::Group)
    } else {
        None
    }
}

fn extend_path(
    path: &AncestorPath<String>,
    element: &IUIAutomationElement,
    identity: String,
) -> AncestorPath<String> {
    unsafe {
        if !element
            .CurrentIsPassword()
            .is_ok_and(|flag| !flag.as_bool())
        {
            return path.extend(identity, "", None, None);
        }
        let control_type = element
            .CurrentControlType()
            .map(|t| t.0)
            .unwrap_or_default();
        let role = element
            .CurrentLocalizedControlType()
            .map(|s| s.to_string())
            .unwrap_or_else(|_| format!("control_type:{control_type}"));
        let name = element.CurrentName().ok().map(|s| s.to_string());
        path.extend(
            identity,
            &role,
            name.as_deref(),
            container_kind(control_type),
        )
    }
}

// Global focus and label relations are not descendants by construction.
// Collect only the requested context, and expose it only after reaching the boundary.
fn scoped_parents(
    target: &IUIAutomationElement,
    config: &WalkConfig<'_>,
    boundary: &[u8],
) -> Option<Vec<IUIAutomationElement>> {
    scoped_chain(
        target,
        config,
        boundary,
        64,
        config.path.tuning.max_ancestor_depth,
    )
}

fn scoped_chain(
    target: &IUIAutomationElement,
    config: &WalkConfig<'_>,
    boundary: &[u8],
    max_depth: u16,
    retain_depth: u32,
) -> Option<Vec<IUIAutomationElement>> {
    let mut current = target.clone();
    let mut parents = Vec::new();
    for distance in 0..=max_depth {
        if Instant::now() >= config.deadline || !in_window(&current, config.window.window_handle) {
            return None;
        }
        let key = runtime_id(&current).ok().flatten();
        if key.as_deref() == Some(boundary) {
            return Some(parents);
        }
        if key.as_deref() == Some(config.root_id) || distance == max_depth {
            return None;
        }
        if distance > 0 && u32::from(distance) <= retain_depth {
            parents.push(current.clone());
        }
        current = unsafe { config.walker.GetParentElement(&current) }.ok()?;
    }
    None
}

fn parent_path(
    parents: Vec<IUIAutomationElement>,
    config: &WalkConfig<'_>,
) -> AncestorPath<String> {
    let mut path = AncestorPath::default();
    for element in parents.into_iter().rev() {
        if Instant::now() >= config.deadline {
            return AncestorPath::default();
        }
        path = match runtime_key(&element).and_then(|key| element_identity(&element, key, config)) {
            Ok(id) => extend_path(&path, &element, id),
            Err(_) => anonymous_path(&path),
        };
    }
    path
}

fn anonymous_path(path: &AncestorPath<String>) -> AncestorPath<String> {
    path.extend(String::new(), "", None, None)
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs for bounded UIA walk"
)]
fn walk(
    element: IUIAutomationElement,
    parent: Option<u32>,
    ancestors: &AncestorPath<String>,
    depth: u16,
    inside_menu: bool,
    config: &WalkConfig<'_>,
    state: &mut WalkState,
    output: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    if state.found_target {
        return Ok(());
    }
    let sampling = super::native_ui_identity::sample_deadline().is_some();
    if state.exhausted(config.max_nodes, config.max_bytes, config.deadline) {
        state.truncated = true;
        return Ok(());
    }
    state.visited += 1;
    if sampling {
        state.read_bytes += 1;
    }
    let inside_menu =
        inside_menu || unsafe { element.CurrentControlType() }.is_ok_and(is_menu_control);
    if config.scope == UiInspectScope::Content && inside_menu {
        return Ok(());
    }
    if !in_window(&element, config.window.window_handle) {
        if depth == 0 {
            return Err(failure("the selected UI root changed windows", false));
        }
        state.incomplete = true;
        return Ok(());
    }
    let key = if depth == 0 {
        Some(config.boundary.to_vec())
    } else {
        runtime_id(&element).ok().flatten()
    };
    let include_ancestors = config.path.tuning.max_ancestor_depth > 0;
    let (child_ancestors, index) = if let Some(key) = key {
        let focused = config.focus_id == Some(&key);
        let is_root = depth == 0 && key == config.root_id;
        let identity = element_identity(&element, key, config)?;
        if depth == 0 && config.selection.is_some_and(|target| target != identity) {
            return Err(failure(
                "the selected UI root is no longer available",
                false,
            ));
        }
        state.found_target = config.element_only
            && super::computer_use_broker::ui_target_matches(true, config.query, |id| {
                id == identity
            });
        let emit = (!config.element_only || state.found_target)
            && (config.scope != UiInspectScope::Menus || inside_menu);
        if emit {
            let (mut node, strings_truncated, patterns) = read_node(
                &element,
                identity.clone(),
                parent,
                Vec::new(),
                config,
                is_root,
            );
            let matches =
                super::computer_use_broker::ui_query_matches(config.matcher, config.query, &node);
            let attach = !matches && focused && !node.is_protected;
            let next_ancestors = if include_ancestors {
                let kind = if node.is_protected || (depth == 0 && config.selection.is_some()) {
                    None
                } else {
                    container_kind(patterns.control_type)
                };
                ancestors.extend(
                    identity.clone(),
                    &node.role,
                    node.name.as_deref(),
                    kind.filter(|k| *k != AncestorKind::Group || node.name.is_some())
                        .or_else(|| (matches || attach).then_some(AncestorKind::Matched)),
                )
            } else {
                AncestorPath::default()
            };
            if matches || attach || sampling {
                let direct = !sampling
                    && config.element_only
                    && depth == 0
                    && !node.is_protected
                    && !is_root
                    && include_ancestors;
                let path = if direct {
                    scoped_parents(&element, config, config.root_id)
                        .map(|parents| parent_path(parents, config))
                        .unwrap_or_default()
                } else {
                    ancestors.clone()
                };
                (node.ancestor_path, node.ancestors) =
                    path.project(config.path.tuning, |id| Some(id.clone()));
            }
            if sampling {
                state.read_bytes = state
                    .read_bytes
                    .saturating_add(
                        serde_json::to_vec(&node).map_or(config.max_bytes, |data| data.len()),
                    )
                    .min(config.max_bytes);
                if strings_truncated || state.read_bytes >= config.max_bytes {
                    state.truncated = true;
                    return Ok(());
                }
            }
            if !matches {
                if attach {
                    patterns.observe(&element, &mut node, config);
                    if node.focused == Some(true) {
                        state.focus.observe(node);
                    }
                }
                (next_ancestors, None)
            } else {
                if !sampling {
                    patterns.observe(&element, &mut node, config);
                }
                let encoded_bytes = if sampling {
                    serde_json::to_vec(&node)
                        .map_or(config.max_bytes.saturating_add(1), |encoded| encoded.len())
                } else {
                    estimated_node_bytes(&mut node, config.max_bytes)
                }
                .saturating_add(OBJECT_REF_BUDGET);
                if state.encoded_bytes.saturating_add(encoded_bytes) > config.max_bytes {
                    state.truncated = true;
                    return Ok(());
                }
                state.encoded_bytes += encoded_bytes;
                state.truncated |= strings_truncated;
                let index = output.len() as u32;
                output.push(node);
                (next_ancestors, Some(index))
            }
        } else {
            let next_ancestors = if include_ancestors && !sampling {
                if depth == 0 && config.selection.is_some() {
                    AncestorPath::default()
                } else {
                    extend_path(ancestors, &element, identity.clone())
                }
            } else {
                ancestors.clone()
            };
            (next_ancestors, None)
        }
    } else {
        state.incomplete = true;
        (
            if include_ancestors {
                anonymous_path(ancestors)
            } else {
                ancestors.clone()
            },
            parent,
        )
    };
    if state.found_target {
        return Ok(());
    }
    let mut sibling = None;
    loop {
        if output.len() >= config.max_nodes
            || state.exhausted(config.max_nodes, config.max_bytes, config.deadline)
        {
            state.truncated = true;
            break;
        }
        let child = match protection::adjacent(
            config.walker,
            sibling.as_ref().unwrap_or(&element),
            sibling.is_none(),
        ) {
            Ok(Some(child)) => child,
            Ok(None) => break,
            Err(_) => {
                state.incomplete = true;
                break;
            }
        };
        if depth >= config.max_depth {
            state.truncated = true;
            break;
        }
        walk(
            child.clone(),
            index,
            &child_ancestors,
            depth + 1,
            inside_menu,
            config,
            state,
            output,
        )?;
        if state.found_target {
            break;
        }
        sibling = Some(child);
    }
    Ok(())
}

// Keep the existing pattern lookups local to a single visit. Query dynamic
// properties only after the selector matches, before charging the wire bytes.
struct SelectionPatterns {
    control_type: i32,
    item: Option<IUIAutomationSelectionItemPattern>,
    read_only: Option<bool>,
}

impl SelectionPatterns {
    fn observe(
        &self,
        element: &IUIAutomationElement,
        node: &mut CollectedUiNode,
        config: &WalkConfig<'_>,
    ) {
        use windows::Win32::UI::Accessibility::{
            UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_HasKeyboardFocusPropertyId,
            UIA_TextControlTypeId,
        };
        if node.is_protected || Instant::now() >= config.deadline {
            return;
        }
        let focus = if config.focused_only {
            Some(true)
        } else {
            // Ignore default values so unsupported properties cannot become false.
            unsafe { element.GetCurrentPropertyValueEx(UIA_HasKeyboardFocusPropertyId, true) }
                .ok()
                .filter(|v| v.vt() == VT_BOOL)
                .and_then(|v| bool::try_from(&v).ok())
        };
        node.focused = focus.filter(|b| *b || config.element_only);
        node.selected = self
            .item
            .as_ref()
            .and_then(|pattern| unsafe { pattern.CurrentIsSelected() }.ok())
            .map(|v| v.as_bool())
            .filter(|b| *b || config.element_only);
        if focus == Some(true)
            && [
                UIA_EditControlTypeId.0,
                UIA_DocumentControlTypeId.0,
                UIA_TextControlTypeId.0,
            ]
            .contains(&self.control_type)
            && Instant::now() < config.deadline
        {
            node.editable = self.read_only.map(|read_only| !read_only);
            node.text_selection = read_text_selection(element, config.deadline);
        }
    }
}

fn text_range_shape(
    count: i32,
    mut compare: impl FnMut(i32) -> Option<i32>,
) -> Option<UiTextSelection> {
    // A partial scan can establish a range but never a caret.
    let mut collapsed = (1..=16).contains(&count);
    for index in 0..count.min(16) {
        match compare(index) {
            Some(n) if n < 0 => return Some(UiTextSelection::Range),
            Some(0) => {}
            _ => collapsed = false,
        }
    }
    collapsed.then_some(UiTextSelection::Caret)
}

fn read_text_selection(
    element: &IUIAutomationElement,
    deadline: Instant,
) -> Option<UiTextSelection> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTextPattern, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
        UIA_TextPatternId,
    };
    unsafe {
        let pattern = element
            .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            .ok()?;
        let ranges = pattern.GetSelection().ok()?;
        text_range_shape(ranges.Length().ok()?, |index| {
            if Instant::now() >= deadline {
                return None;
            }
            let range = ranges.GetElement(index).ok()?;
            range
                .CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &range,
                    TextPatternRangeEndpoint_End,
                )
                .ok()
        })
    }
}

fn read_node(
    element: &IUIAutomationElement,
    fingerprint: String,
    parent_index: Option<u32>,
    ancestor_path: Vec<String>,
    config: &WalkConfig<'_>,
    is_root: bool,
) -> (CollectedUiNode, bool, SelectionPatterns) {
    unsafe {
        let control_type = element
            .CurrentControlType()
            .map(|value| value.0)
            .unwrap_or_default();
        let automation_id = element
            .CurrentAutomationId()
            .map(|value| value.to_string())
            .unwrap_or_default();
        let is_protected = element
            .CurrentIsPassword()
            .map(|value| value.as_bool())
            .unwrap_or(true);

        let (role, role_truncated) = bounded_string(
            element
                .CurrentLocalizedControlType()
                .map(|value| value.to_string())
                .unwrap_or_else(|_| format!("control_type:{control_type}")),
        );
        let (name, name_truncated) = if is_protected {
            (None, false)
        } else {
            let mut raw = element
                .CurrentName()
                .map(|value| value.to_string())
                .unwrap_or_default();
            if raw.trim().is_empty() {
                raw = element
                    .CurrentLabeledBy()
                    .ok()
                    .filter(|label| {
                        label
                            .CurrentIsPassword()
                            .is_ok_and(|value| !value.as_bool())
                    })
                    .filter(|label| scoped_parents(label, config, config.boundary).is_some())
                    .and_then(|label| label.CurrentName().ok())
                    .map(|value| value.to_string())
                    .unwrap_or_default();
            }
            let (value, truncated) = bounded_string(raw);
            ((!value.is_empty()).then_some(value), truncated)
        };

        let invoke = element
            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            .ok();
        let toggle = if is_protected {
            None
        } else {
            element
                .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .ok()
                .and_then(|p| p.CurrentToggleState().ok())
                .and_then(toggle_state)
        };
        let select = element
            .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            .ok();
        let value_pattern = element
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok();
        let (value, value_truncated) = if is_protected {
            (None, false)
        } else if let Some(pattern) = value_pattern.as_ref() {
            let raw = pattern
                .CurrentValue()
                .map(|value| value.to_string())
                .unwrap_or_default();
            let (value, truncated) = bounded_string(raw);
            ((!value.is_empty()).then_some(value), truncated)
        } else {
            (None, false)
        };
        let mut supported_actions = Vec::new();
        if !is_protected && scroll::available(element) {
            supported_actions.push(UiSemanticActionKind::Scroll);
        }
        if invoke.is_some() {
            supported_actions.push(UiSemanticActionKind::Invoke);
        }
        if toggle.is_some() {
            supported_actions.push(UiSemanticActionKind::Toggle);
        }
        if select.is_some() {
            supported_actions.push(UiSemanticActionKind::Select);
        }
        let read_only = value_pattern
            .as_ref()
            .filter(|_| !is_protected)
            .and_then(|pattern| pattern.CurrentIsReadOnly().ok())
            .map(|value| value.as_bool());
        let (range, expansion) = if is_protected {
            (None, None)
        } else {
            controls::observe(element, read_only == Some(false), &mut supported_actions)
        };
        if !is_protected
            && element
                .CurrentIsKeyboardFocusable()
                .map(|value| value.as_bool())
                .unwrap_or(false)
        {
            supported_actions.push(UiSemanticActionKind::Focus);
        }

        let enabled = native_enabled(element, config.automation);
        let enabled = if enabled == UiEnabledState::Unsupported
            && !is_protected
            && !supported_actions.is_empty()
        {
            effective_enabled(
                element,
                config.automation,
                config.walker,
                config.window.window_handle,
                config.root_id,
                config.deadline,
                enabled,
            )
        } else {
            enabled
        };
        (
            CollectedUiNode {
                ancestors: Vec::new(),
                location: Default::default(),
                window_fingerprint: (is_root && !is_protected).then(|| fingerprint.clone()),
                is_collection: [
                    UIA_DataGridControlTypeId.0,
                    UIA_TableControlTypeId.0,
                    UIA_TreeControlTypeId.0,
                    UIA_ListControlTypeId.0,
                ]
                .contains(&control_type),
                collapsed_children: 0,
                native_id: (!is_protected
                    && !automation_id.is_empty()
                    && automation_id.len() <= 512)
                    .then(|| automation_id.clone()),
                parent_index,
                role: if is_root && !is_protected {
                    format!("window/{role}")
                } else {
                    role
                },
                name,
                value,
                is_protected,
                enabled,
                toggle_state: toggle,
                range,
                expansion,
                focused: None,
                selected: None,
                text_selection: None,
                editable: None,
                supported_actions,
                ancestor_path,
                fingerprint,
            },
            role_truncated || name_truncated || value_truncated || automation_id.len() > 512,
            SelectionPatterns {
                control_type,
                item: select,
                read_only,
            },
        )
    }
}

fn bounded_string(mut value: String) -> (String, bool) {
    if value.len() <= MAX_STRING_BYTES {
        return (value, false);
    }
    let mut end = MAX_STRING_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    (value, true)
}

thread_local! { static IDENTITIES: RefCell<IdentityStore<RetainedUiaElement>> = RefCell::new(IdentityStore::new(8192)); }

#[derive(Clone)]
struct RetainedUiaElement {
    element: IUIAutomationElement,
    runtime_id: Vec<u8>,
    window_handle: isize,
    root_id: Vec<u8>,
}

impl NativeElement for RetainedUiaElement {
    fn same_element(&self, other: &Self) -> bool {
        // Compare cached native identity; transient provider errors must not
        // allocate a different identity for the same still-live element.
        self.window_handle == other.window_handle
            && self.root_id == other.root_id
            && self.runtime_id == other.runtime_id
    }
    fn definitely_destroyed(&self) -> bool {
        unsafe { self.element.CurrentProcessId() }.is_err_and(|e| e.code().0 as u32 == 0x80040201)
    }
}

fn runtime_key(element: &IUIAutomationElement) -> Result<Vec<u8>, AgentError> {
    runtime_id(element)?.ok_or_else(|| failure("UI element has an empty runtime identity", false))
}

fn runtime_id(element: &IUIAutomationElement) -> Result<Option<Vec<u8>>, AgentError> {
    use windows::Win32::System::Ole::{
        SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
        SafeArrayGetLBound, SafeArrayGetUBound,
    };
    let array = unsafe { element.GetRuntimeId() }
        .map_err(|_| failure("UI element has no runtime identity", false))?;
    if array.is_null() {
        return Err(failure("UI element has no runtime identity", false));
    }
    let result = (|| unsafe {
        if SafeArrayGetDim(array) != 1 || SafeArrayGetElemsize(array) != 4 {
            return Err(failure("invalid UI runtime identity dimensions", false));
        }
        let lower = SafeArrayGetLBound(array, 1)
            .map_err(|_| failure("invalid UI runtime identity", false))?;
        let upper = SafeArrayGetUBound(array, 1)
            .map_err(|_| failure("invalid UI runtime identity", false))?;
        let length = identity_length(lower, upper)?;
        if length == 0 {
            return Ok(None);
        }
        let mut key = Vec::with_capacity(length * 4);
        for index in lower..=upper {
            let mut value = 0i32;
            SafeArrayGetElement(array, &index, (&mut value as *mut i32).cast())
                .map_err(|_| failure("cannot read UI runtime identity", false))?;
            key.extend_from_slice(&value.to_le_bytes());
        }
        Ok(Some(key))
    })();
    let _ = unsafe { SafeArrayDestroy(array) };
    result
}

fn identity_length(lower: i32, upper: i32) -> Result<usize, AgentError> {
    match i64::from(upper) - i64::from(lower) + 1 {
        len @ 0..=128 => Ok(len as usize),
        ..0 => Err(failure("invalid UI runtime identity range", false)),
        _ => Err(failure("UI runtime identity exceeds bounds", false)),
    }
}

pub(super) fn process_start(process_id: u32) -> Option<u64> {
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.ok()?;
    query_process_start(process)
}

pub(super) fn process_matches(pid: u32, started: u64) -> Option<bool> {
    use windows::Win32::Foundation::ERROR_INVALID_PARAMETER;
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => query_process_start(process).map(|actual| actual == started),
        Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) => {
            Some(false)
        }
        Err(_) => None,
    }
}

pub(super) fn window_closed(pid: u32, started: u64, fingerprint: &str) -> bool {
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};
    IDENTITIES.with(|store| {
        store
            .borrow()
            .destroyed_window(fingerprint, pid, started, |handle| {
                !unsafe { IsWindow(Some(HWND(handle as *mut _))) }.as_bool()
            })
    })
}

fn query_process_start(process: windows::Win32::Foundation::HANDLE) -> Option<u64> {
    unsafe {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let result =
            GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).ok();
        let _ = CloseHandle(process);
        result.map(|_| ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
    }
}

fn process_image(process_id: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?;
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            Default::default(),
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
        .ok();
        let _ = CloseHandle(process);
        result.map(|_| String::from_utf16_lossy(&buffer[..length as usize]))
    }
}

fn path_eq(left: &str, right: &str) -> bool {
    left.replace('/', "\\")
        .eq_ignore_ascii_case(&right.replace('/', "\\"))
}

fn failure(message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind: AgentErrorKind::SessionUnavailable,
        message: message.to_string(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

fn unsupported(message: &str) -> AgentError {
    failure_with_kind(AgentErrorKind::UnsupportedCapability, message, false)
}

fn action_failure(message: &str) -> AgentError {
    failure_with_kind(AgentErrorKind::Internal, message, false)
}

fn failure_with_kind(kind: AgentErrorKind, message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.to_string(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

pub(super) fn retained_element_ids() -> Result<std::collections::HashSet<String>, AgentError> {
    super::native_ui_identity::run(|| Ok(IDENTITIES.with(|store| store.borrow().retained_ids())))
}

#[cfg(test)]
fn retained_element(
    id: &str,
    process_id: u32,
    started: u64,
) -> Result<IUIAutomationElement, AgentError> {
    Ok(retained_identity(id, process_id, started)?.element)
}

fn retained_identity(
    id: &str,
    process_id: u32,
    started: u64,
) -> Result<RetainedUiaElement, AgentError> {
    IDENTITIES.with(|store| store.borrow_mut().get(id, process_id, started))
        .ok_or_else(|| failure("the native UI element was destroyed or belongs to a different process lifetime; search for a new element", false))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION_OBSERVATION_MAX_BYTES: u32 = 1024 * 1024;

    #[test]
    fn runtime_identity_bounds_distinguish_empty_and_invalid_ranges() {
        assert_eq!(identity_length(0, -1).unwrap(), 0);
        assert_eq!(identity_length(7, 7).unwrap(), 1);
        assert_eq!(identity_length(-3, 124).unwrap(), 128);
        assert!(identity_length(0, 128).is_err());
        assert!(identity_length(12, 10).is_err());
        assert!(identity_length(i32::MIN, i32::MAX).is_err());
    }

    #[test]
    fn anonymous_parent_consumes_depth_without_a_label_or_reference() {
        let path = anonymous_path(&AncestorPath::default().extend(
            "section".to_owned(),
            "group",
            Some("Section"),
            Some(AncestorKind::Group),
        ));
        let mut tuning = UiAncestorTuning {
            max_ancestor_depth: 1,
            max_ancestor_labels: 2,
            max_context_ancestors: 2,
        };
        let (labels, refs) = path.project(tuning, |_| {
            panic!("anonymous parent must not issue a reference")
        });
        assert!(labels.is_empty() && refs.is_empty());
        tuning.max_ancestor_depth = 2;
        let (labels, refs) = path.project(tuning, |id| Some(id.clone()));
        assert_eq!(labels, ["Section"]);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].fingerprint, "section");
    }

    #[test]
    fn incomplete_samples_continue_until_the_visit_budget_and_report_truncation() {
        let deadline = Instant::now() + HARD_DEADLINE;
        super::super::native_ui_identity::run_until(deadline, move || {
            let mut state = WalkState {
                incomplete: true,
                visited: 2,
                ..Default::default()
            };
            assert!(!state.exhausted(3, 128, deadline));
            state.visited += 1;
            assert!(state.exhausted(3, 128, deadline));
            state.visited = MAX_VISITS;
            assert!(state.exhausted(MAX_VISITS + 1, 128, deadline));
            assert!(state.finish(Vec::new()).truncated);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[ignore = "requires a selected multi-process UIA window in UIA_TEST_WINDOW"]
    fn live_embedded_controls_resolve_under_the_selected_window() {
        let hwnd = std::env::var("UIA_TEST_WINDOW")
            .unwrap()
            .parse::<isize>()
            .unwrap();
        super::super::native_ui_identity::run(move || {
            let app = application_by_window(hwnd)?;
            let inspect = |selection: Option<&str>| {
                collect_foreground_selection_inner(
                    Some(&app),
                    app.process_id,
                    &app.image_path,
                    10,
                    300,
                    262144,
                    UiInspectScope::All,
                    selection,
                    None,
                    selection.is_some(),
                    &None,
                    false,
                    PathPolicy {
                        tuning: Default::default(),
                        attach_focus: false,
                    },
                )
            };
            let started = Instant::now();
            let tree = inspect(None)?;
            let elapsed = started.elapsed();
            let mut foreign = Vec::new();
            let mut roots = 0;
            for node in &tree.nodes {
                let element =
                    retained_element(&node.fingerprint, app.process_id, app.process_started_at)?;
                if node.window_fingerprint.is_some() {
                    roots += 1;
                }
                if unsafe { element.CurrentProcessId() }.is_ok_and(|id| id as u32 != app.process_id)
                    && !node.is_protected
                {
                    foreign.push(&node.fingerprint);
                }
            }
            println!(
                "visited={}, returned={}, embedded={}, roots={}, truncated={}, elapsed={elapsed:?}",
                tree.visited,
                tree.nodes.len(),
                foreign.len(),
                roots,
                tree.truncated
            );
            assert_eq!(roots, 1);
            let id = foreign.first().expect("embedded control");
            let resolved = application_for_element(app.process_id, &app.image_path, id)?;
            assert_eq!(resolved.window_handle, hwnd);
            let exact = inspect(Some(id))?;
            assert_eq!(exact.nodes.len(), 1);
            assert_eq!(&exact.nodes[0].fingerprint, *id);
            assert!(exact.nodes[0].window_fingerprint.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn retained_controls_are_observed_without_implicit_focus() {
        let _com = ComGuard::initialize().unwrap();
        let client = observation_client().unwrap();
        assert!(!unsafe { client.AutoSetFocus() }.unwrap().as_bool());
    }

    #[test]
    #[ignore = "requires a fresh standard Calculator specified by UIA_TEST_CALCULATOR_PID"]
    fn live_calculator_batch_uses_retained_buttons_within_one_native_wait() {
        use super::super::native_ui_identity::run_guarded;
        let pid: u32 = std::env::var("UIA_TEST_CALCULATOR_PID")
            .unwrap()
            .parse()
            .unwrap();
        let app = running_applications()
            .unwrap()
            .0
            .into_iter()
            .find(|app| {
                app.process_id == pid
                    && app
                        .image_path
                        .to_ascii_lowercase()
                        .ends_with("\\calculatorapp.exe")
            })
            .expect("isolated Calculator window");
        let inspect = || {
            let app = app.clone();
            super::super::native_ui_identity::run(move || {
                collect_foreground_selection_inner(
                    Some(&app),
                    pid,
                    &app.image_path,
                    ACTION_MAX_DEPTH,
                    ACTION_MAX_NODES as u32,
                    ACTION_OBSERVATION_MAX_BYTES,
                    UiInspectScope::All,
                    None,
                    None,
                    false,
                    &None,
                    false,
                    PathPolicy {
                        tuning: UiAncestorTuning::default(),
                        attach_focus: false,
                    },
                )
            })
            .unwrap()
        };
        let digits = |tree: &CollectedUiTree| {
            tree.nodes
                .iter()
                .find(|n| n.native_id.as_deref() == Some("CalculatorResults"))
                .and_then(|n| n.name.as_ref())
                .expect("calculator display")
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
        };
        let tree = inspect();
        assert_eq!(digits(&tree), "0");
        let targets = [
            "num4Button",
            "num8Button",
            "num5Button",
            "num5Button",
            "num8Button",
            "multiplyButton",
            "num5Button",
            "num4Button",
            "divideButton",
            "num5Button",
            "num7Button",
            "equalButton",
        ]
        .map(|id| {
            tree.nodes
                .iter()
                .find(|n| {
                    n.native_id.as_deref() == Some(id)
                        && n.supported_actions.contains(&UiSemanticActionKind::Invoke)
                })
                .unwrap_or_else(|| panic!("missing button {id}"))
                .fingerprint
                .clone()
        });
        for preflight in [true, false] {
            let targets = targets.clone();
            let path = app.image_path.clone();
            let start = Instant::now();
            run_guarded(
                move || {
                    let mut budget = ReadbackBudget::fixture();
                    for (index, target) in targets.into_iter().enumerate() {
                        if preflight {
                            preflight_action(pid, &path, &target, &UiSemanticAction::Invoke)?;
                        } else {
                            apply_action(
                                pid,
                                &path,
                                &target,
                                &UiSemanticAction::Invoke,
                                &mut budget,
                            )
                            .map_err(|(error, _)| error)?;
                        }
                        if index < 2 {
                            println!(
                                "{} Calculator buttons, preflight={preflight}, elapsed={:?}",
                                index + 1,
                                start.elapsed()
                            );
                        }
                    }
                    Ok(())
                },
                || Ok(()),
            )
            .unwrap();
            println!(
                "12 Calculator buttons, preflight={preflight}, elapsed={:?}",
                start.elapsed()
            );
        }
        assert!(digits(&inspect()).starts_with("46002315789"));
    }

    fn collect_foreground(
        expected_process_id: u32,
        expected_image_path: &str,
        max_depth: u16,
        max_nodes: u32,
        max_bytes: u32,
    ) -> Result<CollectedUiTree, AgentError> {
        let expected_image_path = expected_image_path.to_owned();
        super::super::native_ui_identity::run(move || {
            collect_foreground_selection_inner(
                None,
                expected_process_id,
                &expected_image_path,
                max_depth,
                max_nodes,
                max_bytes,
                UiInspectScope::Content,
                None,
                None,
                false,
                &None,
                false,
                PathPolicy {
                    tuning: UiAncestorTuning::default(),
                    attach_focus: false,
                },
            )
        })
    }

    #[test]
    fn ui_ancestors_use_control_types_independently_of_localized_names() {
        assert_eq!(
            container_kind(UIA_WindowControlTypeId.0),
            Some(AncestorKind::Boundary)
        );
        assert_eq!(
            container_kind(UIA_ListControlTypeId.0),
            Some(AncestorKind::Collection)
        );
        assert_eq!(container_kind(0), None);
    }

    #[test]
    fn explicit_enabled_values_and_bounded_control_ancestors() {
        use UiEnabledState::*;
        for value in [true, false] {
            assert_eq!(
                classify_enabled(&VARIANT::from(value), || panic!(
                    "boolean must not use default"
                )),
                UiEnabledState::from_bool(value)
            );
        }
        assert_eq!(classify_enabled(&VARIANT::from(1i32), || false), Unknown);
        assert_eq!(classify_enabled(&VARIANT::default(), || true), Unsupported);
        for (chain, expected) in [
            (vec![(Unsupported, false), (Enabled, true)], Unsupported),
            (vec![(Disabled, false), (Enabled, true)], Disabled),
            (vec![(Enabled, false)], Unknown),
            (vec![(Unknown, true)], Unknown),
        ] {
            let mut iter = chain.into_iter();
            assert_eq!(inherited_enabled(|| iter.next()), expected);
        }
        let mut calls = 0;
        assert_eq!(
            inherited_enabled(|| {
                calls += 1;
                Some((Enabled, false))
            }),
            Unknown
        );
        assert_eq!(calls, 64);
    }

    #[test]
    fn text_selection_needs_known_endpoints_to_report_a_caret() {
        use UiTextSelection::*;
        assert_eq!(text_range_shape(0, |_| panic!()), None);
        assert_eq!(text_range_shape(2, |_| Some(0)), Some(Caret));
        assert_eq!(text_range_shape(2, |i| (i == 1).then_some(-1)), Some(Range));
        assert_eq!(text_range_shape(2, |i| (i == 1).then_some(0)), None);
        assert_eq!(text_range_shape(1, |_| Some(1)), None);
        assert_eq!(text_range_shape(17, |_| Some(0)), None);
    }

    #[test]
    fn menu_classification_uses_native_types_instead_of_localized_names() {
        use windows::Win32::UI::Accessibility::*;
        for kind in [
            UIA_MenuControlTypeId,
            UIA_MenuBarControlTypeId,
            UIA_MenuItemControlTypeId,
        ] {
            assert!(is_menu_control(kind));
        }
        for kind in [
            UIA_ButtonControlTypeId,
            UIA_TextControlTypeId,
            UIA_WindowControlTypeId,
        ] {
            assert!(!is_menu_control(kind));
        }
    }

    #[test]
    fn bounded_strings_stop_on_utf8_boundaries() {
        let source = "界".repeat(MAX_STRING_BYTES);
        let (value, truncated) = bounded_string(source);
        assert!(truncated);
        assert!(value.len() <= MAX_STRING_BYTES);
        assert!(value.is_char_boundary(value.len()));
    }

    #[test]
    fn value_comparison_preserves_all_bstr_units() {
        let text = BSTR::from(" 中文😀\0a");
        assert!(value_matches(&text, &BSTR::from(" 中文😀\0a")));
        assert!(!value_matches(&text, &BSTR::from(" 中文😀\0b")));
        assert!(!value_matches(&BSTR::from("é"), &BSTR::from("e\u{301}")));
        assert!(value_matches(&BSTR::new(), &BSTR::from("")));
        assert!(!value_matches(&BSTR::from("a"), &BSTR::from("a ")));
    }

    #[test]
    fn toggle_state_rejects_indeterminate_or_unknown_values() {
        assert_eq!(toggle_state(ToggleState_Off), Some(false));
        assert_eq!(toggle_state(ToggleState_On), Some(true));
        assert_eq!(toggle_state(ToggleState(2)), None);
        assert_eq!(toggle_state(ToggleState(99)), None);
    }

    #[test]
    fn native_acceptance_does_not_claim_application_state_verification() {
        assert_eq!(AppliedUiAction::accepted().check, None);
    }

    #[test]
    #[ignore = "requires Calculator to be foreground on an interactive Windows desktop"]
    fn live_calculator_tree_and_invoke_use_the_production_uia_adapter() {
        let foreground = resolve_foreground_application().expect("foreground application identity");
        let process_id = foreground.process_id;
        let image_path = foreground.image_path;
        assert!(
            image_path.to_ascii_lowercase().contains("calculator"),
            "foreground app is not Calculator: {image_path}"
        );
        let tree = collect_foreground(
            process_id,
            &image_path,
            ACTION_MAX_DEPTH,
            ACTION_MAX_NODES as u32,
            ACTION_OBSERVATION_MAX_BYTES,
        )
        .expect("Calculator UIA tree");
        let button = tree
            .nodes
            .iter()
            .find(|node| {
                node.supported_actions
                    .contains(&UiSemanticActionKind::Invoke)
                    && node
                        .name
                        .as_deref()
                        .is_some_and(|name| matches!(name, "One" | "1" | "一" | "数字 1"))
            })
            .expect("Calculator digit-one invoke target");
        preflight_action(
            process_id,
            &image_path,
            &button.fingerprint,
            &UiSemanticAction::Invoke,
        )
        .expect("Calculator invoke preflight");
        let result = apply_action(
            process_id,
            &image_path,
            &button.fingerprint,
            &UiSemanticAction::Invoke,
            &mut ReadbackBudget::fixture(),
        )
        .expect("Calculator invoke");
        assert_eq!(result.check, None);
    }

    #[test]
    #[ignore = "requires Settings to be foreground on an interactive Windows desktop"]
    fn live_settings_tree_resolves_the_hosted_application_process() {
        let foreground = resolve_foreground_application().expect("foreground application identity");
        assert!(
            foreground
                .image_path
                .to_ascii_lowercase()
                .contains("systemsettings"),
            "foreground app is not Settings: {}",
            foreground.image_path
        );
        let tree = collect_foreground(
            foreground.process_id,
            &foreground.image_path,
            ACTION_MAX_DEPTH,
            ACTION_MAX_NODES as u32,
            ACTION_OBSERVATION_MAX_BYTES,
        )
        .expect("Settings UIA tree");
        assert!(!tree.nodes.is_empty());
        assert!(tree.nodes.iter().any(|node| {
            node.supported_actions
                .contains(&UiSemanticActionKind::Focus)
                || node
                    .supported_actions
                    .contains(&UiSemanticActionKind::Invoke)
        }));
    }

    #[test]
    #[ignore = "requires Notepad to be foreground on an interactive Windows desktop"]
    fn live_notepad_focus_uses_the_production_uia_adapter() {
        let foreground = resolve_foreground_application().expect("foreground application identity");
        assert!(
            foreground
                .image_path
                .to_ascii_lowercase()
                .contains("notepad"),
            "foreground app is not Notepad: {}",
            foreground.image_path
        );
        let tree = collect_foreground(
            foreground.process_id,
            &foreground.image_path,
            ACTION_MAX_DEPTH,
            ACTION_MAX_NODES as u32,
            ACTION_OBSERVATION_MAX_BYTES,
        )
        .expect("Notepad UIA tree");
        let target = tree
            .nodes
            .iter()
            .find(|node| {
                !node.is_protected
                    && node.name.as_deref() == Some("File")
                    && node
                        .supported_actions
                        .contains(&UiSemanticActionKind::Focus)
            })
            .expect("focusable Notepad target");
        preflight_action(
            foreground.process_id,
            &foreground.image_path,
            &target.fingerprint,
            &UiSemanticAction::Focus,
        )
        .expect("Notepad focus preflight");
        let result = apply_action(
            foreground.process_id,
            &foreground.image_path,
            &target.fingerprint,
            &UiSemanticAction::Focus,
            &mut ReadbackBudget::fixture(),
        )
        .expect("Notepad focus");
        assert_eq!(result.check, Some(UiCheckState::Matched));
    }
}
