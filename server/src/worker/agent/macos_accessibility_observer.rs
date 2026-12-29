//! Bounded macOS Accessibility observation for the active Aqua session.

use desk_agent_protocol::computer_use::UiInspectScope;
use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_void};
use std::time::{Duration, Instant};

use super::native_ui_identity::{IdentityStore, NativeElement, check_mutation};
use super::ui_ancestors::{
    AncestorKind, Path as AncestorPath, PathPolicy, UiAncestorTuning, estimated_node_bytes,
};
use super::ui_readback::{AppliedUiAction, ReadbackBudget};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use desk_agent_protocol::computer_use::{
    ComputerUseAdapterKind, UiEnabledState, UiSemanticAction, UiSemanticActionKind, UiTextSelection,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_diagnose_core::application_batch::UiCheckState;
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use std::cell::RefCell;

use super::computer_use_broker::{
    CollectedUiNode, CollectedUiTree, ObservedApplication, ObservedDesktop,
};

pub(super) type CfTypeRef = *const c_void;
pub(super) type CfStringRef = *const c_void;
pub(super) type CfArrayRef = *const c_void;
pub(super) type CfTypeId = usize;
pub(super) type AxUiElementRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub(super) const AX_SUCCESS: i32 = 0;
const HARD_DEADLINE: Duration = Duration::from_secs(2);
const AX_MESSAGE_TIMEOUT_SECONDS: f32 = 0.1;
// Traversal uses short per-node reads; actions may open a popover or run an
// application handler. Reusing the traversal timeout can report an unknown
// outcome after a successful click. Never retry a mutation on timeout.
const AX_ACTION_TIMEOUT_SECONDS: f32 = 3.0;
const MAX_STRING_BYTES: usize = 16 * 1024;
const OBJECT_REF_BUDGET: usize = 96;
const MAX_BFS_VISITED: usize = 4096;
const MAX_BFS_QUEUE: usize = 8192;
const MAX_GROUP_UNWRAP: usize = 16;
const MAX_WINDOW_TITLE_BYTES: usize = 64;
const AX_ERROR_INVALID_UI_ELEMENT: i32 = -25202;
const CF_NUMBER_SINT64_TYPE: i32 = 4;
pub(super) const CF_NUMBER_DOUBLE_TYPE: i32 = 13;
const AX_VALUE_CGPOINT_TYPE: i32 = 1;
const AX_VALUE_CGSIZE_TYPE: i32 = 2;
const AX_VALUE_RANGE_TYPE: i32 = 4;
pub(super) const CG_WINDOW_LIST_ON_SCREEN_EXCLUDE_DESKTOP: u32 = 1 | 16;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    pub(super) fn AXUIElementCreateApplication(pid: libc::pid_t) -> AxUiElementRef;
    pub(super) fn AXUIElementCreateSystemWide() -> AxUiElementRef;
    pub(super) fn AXUIElementCopyElementAtPosition(
        application: AxUiElementRef,
        x: f32,
        y: f32,
        element: *mut AxUiElementRef,
    ) -> i32;
    pub(super) fn AXUIElementGetPid(element: AxUiElementRef, pid: *mut libc::pid_t) -> i32;
    pub(super) fn AXUIElementCopyAttributeValue(
        element: AxUiElementRef,
        attribute: CfStringRef,
        value: *mut CfTypeRef,
    ) -> i32;
    fn AXUIElementCopyAttributeNames(element: AxUiElementRef, names: *mut CfArrayRef) -> i32;
    fn AXUIElementGetAttributeValueCount(
        element: AxUiElementRef,
        attribute: CfStringRef,
        count: *mut isize,
    ) -> i32;
    fn AXUIElementCopyActionNames(element: AxUiElementRef, names: *mut CfArrayRef) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: AxUiElementRef,
        attribute: CfStringRef,
        settable: *mut bool,
    ) -> i32;
    fn AXUIElementPerformAction(element: AxUiElementRef, action: CfStringRef) -> i32;
    fn AXUIElementSetAttributeValue(
        element: AxUiElementRef,
        attribute: CfStringRef,
        value: CfTypeRef,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: AxUiElementRef, timeout_seconds: f32) -> i32;
    fn AXValueGetTypeID() -> CfTypeId;
    #[cfg(test)]
    fn AXValueCreate(value_type: i32, value_ptr: *const c_void) -> CfTypeRef;
    fn AXValueGetType(value: CfTypeRef) -> i32;
    fn AXValueGetValue(value: CfTypeRef, value_type: i32, value_ptr: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(super) fn CFArrayGetTypeID() -> CfTypeId;
    fn CFRelease(value: CfTypeRef);
    fn CFEqual(a: CfTypeRef, b: CfTypeRef) -> u8;
    fn CFHash(value: CfTypeRef) -> usize;
    pub(super) fn CFRetain(value: CfTypeRef) -> CfTypeRef;
    pub(super) fn CFGetTypeID(value: CfTypeRef) -> CfTypeId;
    fn CFStringGetTypeID() -> CfTypeId;
    fn CFDateGetTypeID() -> CfTypeId;
    fn CFDateGetAbsoluteTime(value: CfTypeRef) -> f64;
    fn CFDateCreate(allocator: CfTypeRef, at: f64) -> CfTypeRef;
    fn CFNumberCreate(allocator: CfTypeRef, number_type: i32, value: *const c_void) -> CfTypeRef;
    fn CFBooleanGetTypeID() -> CfTypeId;
    fn CFBooleanGetValue(value: CfTypeRef) -> bool;
    pub(super) fn CFNumberGetTypeID() -> CfTypeId;
    pub(super) fn CFNumberGetValue(number: CfTypeRef, number_type: i32, value: *mut c_void)
    -> bool;
    static kCFBooleanTrue: CfTypeRef;
    static kCFBooleanFalse: CfTypeRef;
    fn CFStringCreateWithCString(
        allocator: CfTypeRef,
        value: *const c_char,
        encoding: u32,
    ) -> CfStringRef;
    fn CFStringGetLength(value: CfStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        value: CfStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    pub(super) fn CFArrayGetCount(array: CfArrayRef) -> isize;
    pub(super) fn CFArrayGetValueAtIndex(array: CfArrayRef, index: isize) -> CfTypeRef;
}

pub(super) struct OwnedCf(pub(super) CfTypeRef);

impl Clone for OwnedCf {
    fn clone(&self) -> Self {
        Self(unsafe { CFRetain(self.0) })
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: every `OwnedCf` wraps a Create/Copy-rule object.
            unsafe { CFRelease(self.0) };
        }
    }
}

#[derive(Default)]
struct WalkState {
    focus_node: Option<Box<CollectedUiNode>>,
    found_menu_window: bool,
    found_target: bool,
    visited: usize,
    read_bytes: usize,
    encoded_bytes: usize,
    truncated: bool,
}

impl WalkState {
    // A known folded count completes an overview. At the depth boundary,
    // even one unvisited child makes the result partial.
    fn folded_count(&mut self, count: Option<usize>) -> u32 {
        count
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or_else(|| {
                self.truncated = true;
                0
            })
    }

    fn depth_boundary(&mut self, count: Option<usize>, overview: bool) {
        self.truncated |= count.map_or(overview, |n| n > 0);
    }

    fn charge_node(&mut self, bytes: usize, limit: usize, strings_truncated: bool) -> bool {
        if self.encoded_bytes.saturating_add(bytes) > limit {
            self.truncated = true;
            return false;
        }
        self.encoded_bytes += bytes;
        self.truncated |= strings_truncated;
        true
    }
}

struct WalkConfig {
    path: PathPolicy,
    matcher: super::computer_use_broker::UiMatcher,
    query: Option<desk_agent_protocol::computer_use::UiInspectQuery>,
    overview: bool,
    element_only: bool,
    menu_window: Option<String>,
    scope: UiInspectScope,
    process_id: u32,
    process_started_at: u64,
    max_depth: u16,
    max_nodes: usize,
    max_bytes: usize,
    deadline: Instant,
}

pub(super) fn observe_interactive_desktop() -> Result<ObservedDesktop, AgentError> {
    let foreground_application = frontmost_application()?;
    Ok(ObservedDesktop {
        session_id: unsafe { libc::geteuid() }.to_string(),
        foreground_application: Some(foreground_application),
    })
}

#[cfg(test)]
pub(super) fn collect_foreground(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
) -> Result<CollectedUiTree, AgentError> {
    let current = frontmost_application()?;
    if current.process_id != expected_process_id || current.image_path != expected_image_path {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the foreground application changed during inspection",
            true,
        ));
    }
    collect_application(
        expected_process_id,
        expected_image_path,
        max_depth,
        max_nodes,
        max_bytes,
    )
}

#[cfg(test)]
pub(super) fn collect_application(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
) -> Result<CollectedUiTree, AgentError> {
    collect_application_with_scope(
        expected_process_id,
        expected_image_path,
        max_depth,
        max_nodes,
        max_bytes,
        UiInspectScope::Content,
    )
}

#[cfg(test)]
pub(super) fn collect_application_with_scope(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
) -> Result<CollectedUiTree, AgentError> {
    collect_application_with_window_scope(
        expected_process_id,
        expected_image_path,
        max_depth,
        max_nodes,
        max_bytes,
        scope,
        None,
    )
}

#[cfg(test)]
pub(super) fn collect_application_with_window_scope(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
    menu_window: Option<&str>,
) -> Result<CollectedUiTree, AgentError> {
    collect_application_selection(
        expected_process_id,
        expected_image_path,
        None,
        max_depth,
        max_nodes,
        max_bytes,
        scope,
        menu_window,
        None,
        false,
    )
}

pub(super) fn collect_application_with_params(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    menu_window: Option<&str>,
    matcher: super::computer_use_broker::UiMatcher,
    tuning: UiAncestorTuning,
) -> Result<CollectedUiTree, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let params = params.clone();
    let selection = menu_window.map(str::to_owned);
    super::native_ui_identity::run(move || {
        collect_application_with_params_inner(
            expected_process_id,
            &expected_image_path,
            scoped_window_id,
            &params,
            selection.as_deref(),
            matcher,
            tuning,
        )
    })
}

#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "legacy test helper delegating into UiInspectParams inspection"
)]
pub(super) fn collect_application_selection(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
    menu_window: Option<&str>,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    element_only: bool,
) -> Result<CollectedUiTree, AgentError> {
    let params = desk_agent_protocol::computer_use::UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        allow_unfiltered: true,
        overview: false,
        focused_only: false,
        query: query.cloned(),
        element_only,
        scope,
        root: None,
        max_depth,
        max_nodes,
        max_bytes,
    };
    collect_application_with_params(
        expected_process_id,
        expected_image_path,
        scoped_window_id,
        &params,
        menu_window,
        super::computer_use_broker::ui_matcher(&params)?,
        UiAncestorTuning::default(),
    )
}

fn collect_application_with_params_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    params: &desk_agent_protocol::computer_use::UiInspectParams,
    menu_window: Option<&str>,
    matcher: super::computer_use_broker::UiMatcher,
    tuning: UiAncestorTuning,
) -> Result<CollectedUiTree, AgentError> {
    if !crate::macos_permissions::probe().accessibility {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "macOS Accessibility permission is required for semantic UI inspection",
            false,
        ));
    }
    let current = application_by_pid_scoped(expected_process_id, scoped_window_id)?;
    if current.process_id != expected_process_id
        || current.image_path != expected_image_path
        || current.scoped_window_id != scoped_window_id
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application changed during Accessibility inspection",
            true,
        ));
    }
    let app_root = unsafe { AXUIElementCreateApplication(expected_process_id as libc::pid_t) };
    if app_root.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application has no Accessibility root",
            true,
        ));
    }
    let app_root = OwnedCf(app_root);
    let process_started_at = process_start(expected_process_id)?;
    if current.process_started_at != Some(process_started_at) {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application restarted during Accessibility inspection",
            true,
        ));
    }
    let config = WalkConfig {
        path: PathPolicy::for_read(params, tuning),
        matcher,
        query: params.query.clone(),
        overview: params.overview,
        element_only: params.element_only,
        menu_window: menu_window.map(str::to_owned),
        scope: params.scope,
        process_id: expected_process_id,
        process_started_at,
        max_depth: params.max_depth,
        max_nodes: params.max_nodes as usize,
        max_bytes: params.max_bytes as usize,
        deadline: super::native_ui_identity::sample_deadline()
            .unwrap_or_else(|| Instant::now() + HARD_DEADLINE),
    };
    let application_state = params
        .wait
        .is_none()
        .then(|| application_state(expected_process_id))
        .flatten();
    if params.focused_only {
        let mut tree =
            collect_focused_element_scoped(app_root.0, scoped_window_id, menu_window, &config)?;
        let after = application_by_pid_scoped(expected_process_id, scoped_window_id)?;
        if after.process_started_at != current.process_started_at
            || after.scoped_window_id != scoped_window_id
        {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "the selected application restarted during inspection",
                true,
            ));
        }
        tree.application_state = application_state;
        return Ok(tree);
    }
    let selected_root = if let Some(id) = menu_window {
        let selected = retained_element(id, expected_process_id, process_started_at)?;
        if let Some(target_wid) = scoped_window_id {
            let enclosing = element_enclosing_window(selected.0).ok_or_else(|| {
                failure(
                    AgentErrorKind::SessionUnavailable,
                    "the selected UI element is not bound to the approved scoped window",
                    true,
                )
            })?;
            if ax_element_window_id(enclosing.0)? != target_wid {
                return Err(failure(
                    AgentErrorKind::PermissionDenied,
                    "the selected UI root does not belong to the approved scoped window",
                    false,
                ));
            }
        }
        Some(selected)
    } else if let Some(target_wid) = scoped_window_id {
        Some(find_unique_scoped_ax_window(app_root.0, target_wid)?)
    } else {
        None
    };
    let ancestor_boundary = selected_root.as_ref().map(|el| el.0);
    let root_for_timeout = selected_root.as_ref().unwrap_or(&app_root);
    set_messaging_timeout(root_for_timeout.0)?;
    let mut state = WalkState::default();
    let mut nodes = Vec::new();
    bfs_collect(
        app_root.0,
        selected_root.as_ref().unwrap_or(&app_root).clone(),
        selected_root.is_none(),
        ancestor_boundary,
        &config,
        &mut state,
        &mut nodes,
    )?;
    if ((menu_window.is_some() && !state.found_menu_window)
        || (config.element_only && !state.found_target))
        && !(state.truncated && super::native_ui_identity::sample_deadline().is_some())
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected UI root was not found within the bounded search",
            true,
        ));
    }
    let after = application_by_pid_scoped(expected_process_id, scoped_window_id)?;
    if after.process_started_at != current.process_started_at
        || after.scoped_window_id != scoped_window_id
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application restarted during inspection",
            true,
        ));
    }
    Ok(CollectedUiTree {
        application_state,
        focus_node: state.focus_node,
        nodes,
        visited: state.visited as u32,
        read_bytes: state.read_bytes as u32,
        truncated: state.truncated,
    })
}

pub(super) fn foreground_contains_protected_control_with_retry(
    expected_process_id: u32,
    expected_image_path: &str,
    retry_invalid_element: bool,
) -> Result<bool, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    super::native_ui_identity::run(move || {
        let scan_once = || -> Result<Result<bool, ScanFailure>, AgentError> {
            let before = frontmost_application()?;
            if before.process_id != expected_process_id || before.image_path != expected_image_path
            {
                return Err(protection_scan_error("foreground application changed"));
            }
            let root = unsafe { AXUIElementCreateApplication(expected_process_id as libc::pid_t) };
            if root.is_null() {
                return Err(protection_scan_error(
                    "application has no Accessibility root",
                ));
            }
            let protected = match scan_protected_controls_raw(
                OwnedCf(root),
                expected_process_id,
                "foreground_application",
            ) {
                Ok(protected) => protected,
                Err(failure) => return Ok(Err(failure)),
            };
            let after = frontmost_application()?;
            if after.process_id != before.process_id
                || after.image_path != before.image_path
                || after.process_started_at != before.process_started_at
                || after.scoped_window_id != before.scoped_window_id
            {
                return Err(protection_scan_error(
                    "foreground application changed during scan",
                ));
            }
            Ok(Ok(protected))
        };
        match scan_once()? {
            Ok(protected) => Ok(protected),
            Err(first) if retry_invalid_element && first.invalid_element => {
                std::thread::sleep(Duration::from_millis(120));
                scan_once()?.map_err(|second| second.error)
            }
            Err(first) => Err(first.error),
        }
    })
}

#[derive(Debug)]
struct ScanFailure {
    error: AgentError,
    invalid_element: bool,
}

impl From<AgentError> for ScanFailure {
    fn from(error: AgentError) -> Self {
        Self {
            error,
            invalid_element: false,
        }
    }
}

// Screenshot preflight is not a model-facing UI projection. Walk every reachable
// child without depth/node/text budgets, retaining only native identity metadata.
// A separate deadline bounds unresponsive or continuously changing applications.
fn protection_scan_error(detail: &str) -> AgentError {
    tracing::warn!(detail, "screenshot protected-control scan incomplete");
    failure(
        AgentErrorKind::SessionUnavailable,
        &format!(
            "screenshot safety check could not complete: {detail}; retry after the application responds"
        ),
        true,
    )
}

struct ProtectionElement(OwnedCf, Option<CGRect>);

impl PartialEq for ProtectionElement {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_element(&other.0)
    }
}
impl Eq for ProtectionElement {}
impl std::hash::Hash for ProtectionElement {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(unsafe { CFHash(self.0.0) });
    }
}

#[derive(Debug, Clone, Copy)]
struct ProtectionScanPosition {
    node_index: usize,
    parent_index: Option<usize>,
    depth: usize,
    child_index: usize,
}

fn scan_protection_graph<T: Eq + std::hash::Hash>(
    root: T,
    deadline: Instant,
    mut inspect: impl FnMut(&T, ProtectionScanPosition) -> Result<(bool, Vec<T>), ScanFailure>,
) -> Result<bool, ScanFailure> {
    let mut pending = vec![(root, None, 0, 0)];
    let mut visited = std::collections::HashSet::new();
    while let Some((element, parent_index, depth, child_index)) = pending.pop() {
        if Instant::now() >= deadline {
            return Err(protection_scan_error("Accessibility traversal timed out").into());
        }
        if visited.contains(&element) {
            continue;
        }
        let node_index = visited.len();
        let (protected, children) = inspect(
            &element,
            ProtectionScanPosition {
                node_index,
                parent_index,
                depth,
                child_index,
            },
        )?;
        if protected {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Err(protection_scan_error("Accessibility traversal timed out").into());
        }
        visited.insert(element);
        pending.extend(
            children
                .into_iter()
                .enumerate()
                .map(|(index, child)| (child, Some(node_index), depth + 1, index)),
        );
    }
    Ok(false)
}

// Native host chrome can advertise AXChildren while both children APIs return
// kAXErrorFailure. These controls cannot contain sensitive input; continue
// scanning the rest of the window instead of rejecting the screenshot.
fn ignore_host_chrome_children_error(
    is_host_application: bool,
    attribute: &str,
    status: i32,
    role: Option<&str>,
    subrole: Option<&str>,
) -> bool {
    is_host_application
        && attribute == "AXChildren"
        && status == -25200
        && (role == Some("AXMenuBar")
            || (role == Some("AXButton")
                && matches!(
                    subrole,
                    Some(
                        "AXFullScreenButton"
                            | "AXCloseButton"
                            | "AXMinimizeButton"
                            | "AXZoomButton"
                    )
                )))
}

fn protection_attribute_raw(
    element: AxUiElementRef,
    name: &str,
    is_host_application: bool,
) -> Result<Option<OwnedCf>, ScanFailure> {
    let attribute = create_string(name).ok_or_else(|| {
        ScanFailure::from(protection_scan_error(
            "could not allocate Accessibility attribute",
        ))
    })?;
    let mut value = std::ptr::null();
    let started = Instant::now();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &mut value) };
    let elapsed = started.elapsed();
    let value = (!value.is_null()).then_some(OwnedCf(value));
    match status {
        AX_SUCCESS if value.is_some() => Ok(value),
        // Optional attributes: kAXErrorAttributeUnsupported / kAXErrorNoValue.
        -25205 | -25212 => Ok(None),
        // Stale AX element torn down mid-walk: fail immediately without extra diagnostic IPCs.
        AX_ERROR_INVALID_UI_ELEMENT => Err(ScanFailure {
            error: protection_scan_error(&format!(
                "reading {name} failed (AX error {AX_ERROR_INVALID_UI_ELEMENT})"
            )),
            invalid_element: true,
        }),
        _ => {
            log_protection_attribute_failure(element, name, status, elapsed, value.is_some());
            let role = attribute_string(element, "AXRole");
            let subrole = attribute_string(element, "AXSubrole");
            if ignore_host_chrome_children_error(
                is_host_application,
                name,
                status,
                role.as_deref(),
                subrole.as_deref(),
            ) {
                tracing::warn!(
                    attribute = name,
                    ax_status = status,
                    role = ?role,
                    subrole = ?subrole,
                    "skipping unavailable host chrome children during screenshot safety scan"
                );
                return Ok(None);
            }
            Err(ScanFailure::from(protection_scan_error(&format!(
                "reading {name} failed (AX error {status})"
            ))))
        }
    }
}

fn protection_attribute(
    element: AxUiElementRef,
    name: &str,
    is_host_application: bool,
) -> Result<Option<OwnedCf>, AgentError> {
    protection_attribute_raw(element, name, is_host_application).map_err(|failure| failure.error)
}

// Probe structure only on failure. Never read titles, identifiers, values or text.
// These diagnostics must not change the original scan result or retry capture.
fn log_protection_attribute_failure(
    element: AxUiElementRef,
    name: &str,
    status: i32,
    elapsed: Duration,
    had_value: bool,
) {
    let diagnostic_started = Instant::now();
    let role = attribute_string(element, "AXRole");
    let subrole = attribute_string(element, "AXSubrole");
    let mut names = std::ptr::null();
    let names_status = unsafe { AXUIElementCopyAttributeNames(element, &mut names) };
    let names = (!names.is_null()).then_some(OwnedCf(names));
    let advertised = names
        .as_ref()
        .filter(|value| {
            names_status == AX_SUCCESS && unsafe { CFGetTypeID(value.0) == CFArrayGetTypeID() }
        })
        .map(|value| {
            (0..unsafe { CFArrayGetCount(value.0) }).any(|index| {
                cf_string(unsafe { CFArrayGetValueAtIndex(value.0, index) }).as_deref()
                    == Some(name)
            })
        });
    let mut count = 0_isize;
    let attribute = create_string("AXChildren");
    let count_status = attribute.as_ref().map(|attribute| unsafe {
        AXUIElementGetAttributeValueCount(element, attribute.0, &mut count)
    });
    let children_count = (count_status == Some(AX_SUCCESS)).then_some(count);
    tracing::warn!(
        attribute = name, ax_status = status, read_elapsed_ms = elapsed.as_millis() as u64,
        had_value, role = ?role, subrole = ?subrole, attribute_names_status = names_status,
        attribute_advertised = ?advertised, children_count_status = ?count_status,
        children_count = ?children_count, diagnostics_elapsed_ms = diagnostic_started.elapsed().as_millis() as u64,
        "screenshot safety attribute read failed"
    );
}

// AXHidden and native window/scroll clipping describe the captured content.
// Do not use application activation or desktop occlusion: a background window
// is captured independently of other applications covering it.
fn protection_bounds(element: AxUiElementRef) -> Option<CGRect> {
    let origin = attribute_point(element, "AXPosition")?;
    let size = attribute_size(element, "AXSize")?;
    [origin.x, origin.y, size.width, size.height]
        .iter()
        .all(|v| v.is_finite())
        .then(|| CGRect::new(&origin, &size))
}

fn clip_protection_bounds(bounds: CGRect, clip: Option<CGRect>) -> CGRect {
    let Some(clip) = clip else {
        return bounds;
    };
    let left = bounds.origin.x.max(clip.origin.x);
    let top = bounds.origin.y.max(clip.origin.y);
    let right = (bounds.origin.x + bounds.size.width).min(clip.origin.x + clip.size.width);
    let bottom = (bounds.origin.y + bounds.size.height).min(clip.origin.y + clip.size.height);
    CGRect::new(
        &CGPoint::new(left, top),
        &CGSize::new((right - left).max(0.0), (bottom - top).max(0.0)),
    )
}

fn protected_input_visible(hidden: bool, bounds: Option<CGRect>, clip: Option<CGRect>) -> bool {
    if hidden {
        return false;
    }
    if clip.is_some_and(|clip| clip.size.width <= 0.0 || clip.size.height <= 0.0) {
        return false;
    }
    bounds.is_none_or(|bounds| {
        let visible = clip_protection_bounds(bounds, clip);
        visible.size.width > 0.0 && visible.size.height > 0.0
    })
}

fn role_can_contain_sensitive_value(role: Option<&str>) -> bool {
    matches!(
        role,
        None | Some(
            "AXUnknown" | "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSecureTextField"
        )
    )
}

fn scan_protected_controls_raw(
    root: OwnedCf,
    process_id: u32,
    scope: &str,
) -> Result<bool, ScanFailure> {
    let scan_id = uuid::Uuid::new_v4().to_string();
    let span = tracing::warn_span!("screenshot_safety_scan", %scan_id, process_id, scope);
    let _entered = span.enter();
    let started = Instant::now();
    let mut visited_nodes = 0_usize;
    set_messaging_timeout(root.0)?;
    let root_clip = if scope == "selected_window" {
        protection_bounds(root.0)
    } else {
        None
    };
    let result: Result<bool, ScanFailure> = scan_protection_graph(
        ProtectionElement(root, root_clip),
        Instant::now() + Duration::from_secs(10),
        |element, position| {
            visited_nodes += 1;
            let span = tracing::warn_span!("screenshot_safety_node",
                node_index = position.node_index, parent_index = ?position.parent_index,
                depth = position.depth, child_index = position.child_index,
                native_hash = unsafe { CFHash(element.0.0) });
            let _entered = span.enter();
            let hidden = attribute_bool(element.0.0, "AXHidden") == Some(true);
            let role = attribute_string(element.0.0, "AXRole");
            if hidden
                || (role.as_deref() == Some("AXWindow")
                    && attribute_bool(element.0.0, "AXMinimized") == Some(true))
            {
                return Ok((false, Vec::new()));
            }
            // Groups/buttons do not expose sensitive input values themselves;
            // continue through their children without querying optional subroles.
            if role_can_contain_sensitive_value(role.as_deref())
                && protected_input_visible(false, protection_bounds(element.0.0), element.1)
            {
                let subrole = protection_attribute_raw(
                    element.0.0,
                    "AXSubrole",
                    process_id == std::process::id(),
                )?;
                let protected = role.as_deref() == Some("AXSecureTextField")
                    || subrole.as_ref().and_then(|v| cf_string(v.0)).as_deref()
                        == Some("AXSecureTextField");
                if protected {
                    return Ok((true, Vec::new()));
                }
            }
            let clip = if matches!(role.as_deref(), Some("AXWindow" | "AXScrollArea")) {
                protection_bounds(element.0.0)
                    .map(|bounds| clip_protection_bounds(bounds, element.1))
                    .or(element.1)
            } else {
                element.1
            };
            if clip.is_some_and(|bounds| bounds.size.width <= 0.0 || bounds.size.height <= 0.0) {
                return Ok((false, Vec::new()));
            }
            let Some(children) = protection_attribute_raw(
                element.0.0,
                "AXChildren",
                process_id == std::process::id(),
            )?
            else {
                return Ok((false, Vec::new()));
            };
            if unsafe { CFGetTypeID(children.0) != CFArrayGetTypeID() } {
                return Err(protection_scan_error("invalid Accessibility children").into());
            }
            let count = unsafe { CFArrayGetCount(children.0) }.max(0);
            let mut pending = Vec::new();
            for index in 0..count {
                let child = unsafe { CFArrayGetValueAtIndex(children.0, index) };
                if child.is_null() {
                    return Err(protection_scan_error("invalid Accessibility child").into());
                }
                pending.push(ProtectionElement(OwnedCf(unsafe { CFRetain(child) }), clip));
            }
            Ok((false, pending))
        },
    );
    if result.is_err() {
        tracing::warn!(
            visited_nodes,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "screenshot safety scan aborted before capture"
        );
    } else {
        tracing::debug!(visited_nodes, elapsed_ms = started.elapsed().as_millis() as u64,
            protected = ?result.as_ref().ok(), "screenshot safety scan completed");
    }
    result
}

#[cfg(test)]
pub(super) fn preflight_action(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<(), AgentError> {
    preflight_action_scoped(
        expected_process_id,
        expected_image_path,
        None,
        target_fingerprint,
        action,
    )
}

pub(super) fn preflight_action_scoped(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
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
            scoped_window_id,
            &target_fingerprint,
            &action,
        )
    })
}

fn preflight_action_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<(), AgentError> {
    let element = locate_action_target(
        expected_process_id,
        expected_image_path,
        scoped_window_id,
        target_fingerprint,
    )?;
    validate_action_target(element.0, action).map(|_| ())
}

pub(super) fn resolve_window_capture_target_scoped(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
    retry_invalid_element: bool,
) -> Result<super::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    super::native_ui_identity::run(move || {
        match resolve_window_capture_target_inner_raw(
            expected_process_id,
            &expected_image_path,
            scoped_window_id,
            &target_fingerprint,
        ) {
            Ok(target) => Ok(target),
            Err(first) if retry_invalid_element && first.invalid_element => {
                std::thread::sleep(Duration::from_millis(120));
                resolve_window_capture_target_inner_raw(
                    expected_process_id,
                    &expected_image_path,
                    scoped_window_id,
                    &target_fingerprint,
                )
                .map_err(|second| second.error)
            }
            Err(first) => Err(first.error),
        }
    })
}

#[cfg(test)]
pub(super) fn resolve_window_capture_target(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
) -> Result<super::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    resolve_window_capture_target_scoped(
        expected_process_id,
        expected_image_path,
        None,
        target_fingerprint,
        true,
    )
}

fn resolve_window_capture_target_inner_raw(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
) -> Result<super::collectors::screen_capture::WindowCaptureTarget, ScanFailure> {
    let element = locate_action_target(
        expected_process_id,
        expected_image_path,
        scoped_window_id,
        target_fingerprint,
    )?;
    let role = attribute_string(element.0, "AXRole").unwrap_or_default();
    if role != "AXWindow" {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "the owner-selected Accessibility reference is no longer a window",
            false,
        )
        .into());
    }
    if attribute_bool(element.0, "AXMinimized").unwrap_or(false) {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected window is minimized; restore it before requesting a fresh screenshot",
            true,
        )
        .into());
    }
    if scan_protected_controls_raw(
        OwnedCf(unsafe { CFRetain(element.0) }),
        expected_process_id,
        "selected_window",
    )? {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "the selected window contains a protected UI control",
            false,
        )
        .into());
    }
    let title = attribute_string(element.0, "AXTitle").unwrap_or_default();
    let position = attribute_point(element.0, "AXPosition").ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "the selected window no longer exposes a capture position",
            true,
        )
    })?;
    let size = attribute_size(element.0, "AXSize").ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "the selected window no longer exposes a capture size",
            true,
        )
    })?;
    if !position.x.is_finite()
        || !position.y.is_finite()
        || !size.width.is_finite()
        || !size.height.is_finite()
        || size.width <= 0.0
        || size.height <= 0.0
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected window has invalid capture bounds",
            true,
        )
        .into());
    }
    Ok(super::collectors::screen_capture::WindowCaptureTarget {
        process_id: expected_process_id,
        title,
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    })
}

#[cfg(test)]
pub(super) fn apply_action(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<AppliedUiAction, AgentError> {
    apply_action_scoped_with_effect(
        expected_process_id,
        expected_image_path,
        None,
        target_fingerprint,
        action,
        &mut ReadbackBudget::fixture(),
    )
    .map_err(|(err, _)| err)
}

pub(super) fn apply_action_scoped_with_effect(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
    action: &UiSemanticAction,
    budget: &mut ReadbackBudget,
) -> Result<AppliedUiAction, (AgentError, bool)> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    let action = action.clone();
    budget.run(move |budget| {
        apply_action_inner_with_effect(
            expected_process_id,
            &expected_image_path,
            scoped_window_id,
            &target_fingerprint,
            &action,
            budget,
        )
    })?
}

fn apply_action_inner_with_effect(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
    action: &UiSemanticAction,
    budget: &mut ReadbackBudget,
) -> Result<AppliedUiAction, (AgentError, bool)> {
    let element = locate_action_target(
        expected_process_id,
        expected_image_path,
        scoped_window_id,
        target_fingerprint,
    )
    .map_err(|err| (err, false))?;
    let invoke = validate_action_target(element.0, action).map_err(|err| (err, false))?;
    let confirm_identity = || {
        // The retained element must still belong to the original process and window.
        let current = locate_action_target(
            expected_process_id,
            expected_image_path,
            scoped_window_id,
            target_fingerprint,
        )?;
        if !current.same_element(&element) {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "Accessibility target changed",
                false,
            ));
        }
        Ok(())
    };
    let mut submitted = |expected: Option<OwnedCf>| {
        let mut action_result = AppliedUiAction::accepted();
        let mut restore_timeout = true;
        action_result.check = Some(
            budget
                .verify_sync(|| {
                    if restore_timeout {
                        if set_messaging_timeout(element.0).is_err() {
                            return Ok(None);
                        }
                        restore_timeout = false;
                    }
                    confirm_identity()?;
                    let observed = guarded_control_read(element.0, || match action {
                        UiSemanticAction::Select => attribute_bool(element.0, "AXSelected"),
                        UiSemanticAction::Focus => attribute_bool(element.0, "AXFocused"),
                        UiSemanticAction::Toggle { desired } => {
                            attribute_toggle_state(element.0).map(|value| value == *desired)
                        }
                        UiSemanticAction::SetValue { .. } => {
                            let actual = copy_attribute(element.0, "AXValue")?;
                            native_value_matches(expected.as_ref()?.0, actual.0)
                        }
                        UiSemanticAction::Invoke
                        | UiSemanticAction::SetRangeValue { .. }
                        | UiSemanticAction::SetExpanded { .. }
                        | UiSemanticAction::Scroll { .. } => {
                            unreachable!()
                        }
                    })?;
                    confirm_identity()?;
                    Ok(observed)
                })
                .map_err(|err| (err, true))?,
        );
        Ok(action_result)
    };
    match action {
        UiSemanticAction::Invoke => {
            let name = invoke.expect("validated invoke has a native action");
            check_mutation().map_err(|err| (err, false))?;
            perform_action(element.0, name).map_err(|err| (err, true))?;
            Ok(AppliedUiAction::accepted())
        }
        UiSemanticAction::Select => {
            check_mutation().map_err(|err| (err, false))?;
            set_bool_attribute(element.0, "AXSelected", true).map_err(|err| (err, true))?;
            submitted(None)
        }
        UiSemanticAction::Toggle { desired } => {
            let before = guarded_control_read(element.0, || attribute_toggle_state(element.0))
                .map_err(|err| (err, false))?
                .ok_or_else(|| {
                    (
                        failure(
                            AgentErrorKind::UnsupportedCapability,
                            "the Accessibility target has no boolean toggle state",
                            false,
                        ),
                        false,
                    )
                })?;
            if before != *desired {
                check_mutation().map_err(|err| (err, false))?;
                perform_action(element.0, "AXPress").map_err(|err| (err, true))?;
                submitted(None)
            } else {
                confirm_identity().map_err(|err| (err, false))?;
                check_mutation().map_err(|err| (err, false))?;
                Ok(AppliedUiAction {
                    check: Some(UiCheckState::AlreadySatisfied),
                })
            }
        }
        UiSemanticAction::Focus => {
            check_mutation().map_err(|err| (err, false))?;
            set_bool_attribute(element.0, "AXFocused", true).map_err(|err| (err, true))?;
            submitted(None)
        }
        UiSemanticAction::SetValue { value } => {
            if value.len() > MAX_STRING_BYTES {
                return Err((
                    failure(
                        AgentErrorKind::OutputLimitExceeded,
                        "the Accessibility value exceeds its bounded action ceiling",
                        false,
                    ),
                    false,
                ));
            }
            let current = guarded_control_read(element.0, || copy_attribute(element.0, "AXValue")).map_err(|err| (err,false))?.ok_or_else(|| {
                (
                    failure(
                        AgentErrorKind::InvalidInput,
                        "Cannot read the native AXValue type; inspect the current UI before choosing another action. No write was attempted.",
                        false,
                    ),
                    false,
                )
            })?;
            let value_ref = encode_native_value(current.0, value).map_err(|err| (err, false))?;
            check_mutation().map_err(|err| (err, false))?;
            set_attribute(element.0, "AXValue", value_ref.0).map_err(|err| (err, true))?;
            submitted(Some(value_ref))
        }
        UiSemanticAction::SetRangeValue { .. }
        | UiSemanticAction::SetExpanded { .. }
        | UiSemanticAction::Scroll { .. } => Err((
            failure(
                AgentErrorKind::UnsupportedCapability,
                "this Accessibility semantic action is not enabled by the macOS adapter",
                false,
            ),
            false,
        )),
    }
}

fn locate_action_target(
    expected_process_id: u32,
    expected_image_path: &str,
    scoped_window_id: Option<u32>,
    target_fingerprint: &str,
) -> Result<OwnedCf, AgentError> {
    if !crate::macos_permissions::probe().accessibility {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "macOS Accessibility permission is required for semantic UI actions",
            false,
        ));
    }
    let current = application_by_pid_scoped(expected_process_id, scoped_window_id)?;
    if current.process_id != expected_process_id
        || current.image_path != expected_image_path
        || current.scoped_window_id != scoped_window_id
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application changed before the Accessibility action",
            false,
        ));
    }
    let element = retained_element(
        target_fingerprint,
        expected_process_id,
        process_start(expected_process_id)?,
    )?;
    if let Some(target_wid) = scoped_window_id {
        let enclosing = element_enclosing_window(element.0).ok_or_else(|| {
            failure(
                AgentErrorKind::SessionUnavailable,
                "the selected control is no longer inside its scoped macOS window",
                true,
            )
        })?;
        if ax_element_window_id(enclosing.0)? != target_wid {
            return Err(failure(
                AgentErrorKind::PermissionDenied,
                "target control does not belong to the approved scoped macOS window",
                false,
            ));
        }
    }
    set_messaging_timeout(element.0)?;
    Ok(element)
}

pub(super) fn ax_attribute_optional(
    element: AxUiElementRef,
    attribute: &str,
) -> Result<Option<OwnedCf>, i32> {
    let Some(attr) = create_string(attribute) else {
        return Err(-25200);
    };
    let mut value = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attr.0, &mut value) };
    let value = (!value.is_null()).then_some(OwnedCf(value));
    match status {
        AX_SUCCESS if value.is_some() => Ok(value),
        -25205 | -25212 => Ok(None),
        _ => Err(status),
    }
}

pub(super) fn read_control_roles(element: AxUiElementRef) -> Result<(String, String, bool), i32> {
    let role = match ax_attribute_optional(element, "AXRole")? {
        Some(value) => cf_string(value.0).unwrap_or_else(|| "AXUnknown".into()),
        None => "AXUnknown".into(),
    };
    let subrole = match ax_attribute_optional(element, "AXSubrole") {
        Ok(None) => Some(String::new()),
        Ok(Some(value)) => cf_string(value.0),
        Err(AX_ERROR_INVALID_UI_ELEMENT) => return Err(AX_ERROR_INVALID_UI_ELEMENT),
        Err(_) => None,
    };
    let protected = role == "AXSecureTextField"
        || subrole
            .as_deref()
            .is_none_or(|value| value == "AXSecureTextField");
    Ok((role, subrole.unwrap_or_default(), protected))
}

pub(super) fn control_roles(element: AxUiElementRef) -> (String, String, bool) {
    match read_control_roles(element) {
        Ok(tuple) => tuple,
        Err(_) => ("AXUnknown".into(), String::new(), true),
    }
}

// Semantic actions and values require a known role, even when AXEnabled is absent.
fn semantic_protected(role: &str, subrole: &str, protected: bool) -> bool {
    protected || role.is_empty() || role == "AXUnknown" || subrole == "AXUnknown"
}

fn guarded_control_read<T>(
    element: AxUiElementRef,
    read: impl FnOnce() -> Option<T>,
) -> Result<Option<T>, AgentError> {
    check_mutation()?;
    let (role, subrole, protected) = control_roles(element);
    if enabled_state(element)
        .check_action(
            Some(ComputerUseAdapterKind::MacosAccessibility),
            semantic_protected(&role, &subrole, protected),
            true,
        )
        .is_err()
    {
        return Ok(None);
    }
    check_mutation()?;
    let result = read();
    check_mutation()?;
    Ok(result)
}

fn invoke_name(names: &[String]) -> Option<&'static str> {
    ["AXPress", "AXConfirm"]
        .into_iter()
        .find(|candidate| names.iter().any(|name| name == candidate))
}

fn validate_action_target(
    element: AxUiElementRef,
    action: &UiSemanticAction,
) -> Result<Option<&'static str>, AgentError> {
    let (role, subrole, protected) = control_roles(element);
    if semantic_protected(&role, &subrole, protected) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "secure Accessibility fields cannot receive semantic actions",
            false,
        ));
    }
    enabled_state(element)
        .check_action(
            Some(ComputerUseAdapterKind::MacosAccessibility),
            protected,
            true,
        )
        .map_err(|reason| failure(AgentErrorKind::InvalidInput, reason, false))?;
    let mut invoke = None;
    let supported = match action {
        UiSemanticAction::Invoke => {
            invoke = invoke_name(&action_names(element));
            invoke.is_some()
        }
        UiSemanticAction::Select => attribute_settable(element, "AXSelected"),
        UiSemanticAction::SetValue { .. } => {
            attribute_settable(element, "AXValue")
                && guarded_control_read(element, || copy_attribute(element, "AXValue"))?
                    .is_some_and(|value| native_value_supported(value.0))
        }
        UiSemanticAction::Focus => attribute_settable(element, "AXFocused"),
        UiSemanticAction::Toggle { .. } => {
            action_names(element).iter().any(|name| name == "AXPress")
                && guarded_control_read(element, || attribute_toggle_state(element))?.is_some()
        }
        UiSemanticAction::SetRangeValue { .. }
        | UiSemanticAction::SetExpanded { .. }
        | UiSemanticAction::Scroll { .. } => false,
    };
    if supported {
        Ok(invoke)
    } else {
        Err(failure(
            AgentErrorKind::UnsupportedCapability,
            "the Accessibility target does not support the requested semantic action",
            false,
        ))
    }
}

fn is_menu_role(role: &str) -> bool {
    matches!(
        role,
        "AXMenuBar" | "AXMenuBarItem" | "AXMenu" | "AXMenuItem"
    )
}

fn element_identity(element: AxUiElementRef, config: &WalkConfig) -> Result<String, AgentError> {
    let retained = OwnedCf(unsafe { CFRetain(element) });
    let key = unsafe { CFHash(element) }.to_le_bytes().to_vec();
    IDENTITIES.with(|store| {
        store
            .borrow_mut()
            .identify(config.process_id, config.process_started_at, key, retained)
    })
}

struct QueueEntry {
    element: OwnedCf,
    parent: Option<(Option<u32>, String)>,
    ancestors: AncestorPath<OwnedCf>,
    depth: u16,
    unwrap_used: usize,
    inside_menu: bool,
    within_window: bool,
}

fn ax_children_count(element: AxUiElementRef, attribute: &str) -> Option<usize> {
    let attr = create_string(attribute)?;
    let mut count = 0_isize;
    let status = unsafe { AXUIElementGetAttributeValueCount(element, attr.0, &mut count) };
    (status == AX_SUCCESS && count >= 0).then_some(count as usize)
}

fn element_within_window_boundary(element: AxUiElementRef, boundary: AxUiElementRef) -> bool {
    if unsafe { CFEqual(element, boundary) != 0 } {
        return true;
    }
    if let Some(enclosing) = element_enclosing_window(element)
        && unsafe { CFEqual(enclosing.0, boundary) != 0 }
    {
        return true;
    }
    let mut current = copy_attribute(element, "AXParent");
    for _ in 0..32 {
        let Some(parent) = current else {
            break;
        };
        if unsafe { CFEqual(parent.0, boundary) != 0 } {
            return true;
        }
        current = copy_attribute(parent.0, "AXParent");
    }
    false
}

fn container_kind(role: &str) -> Option<AncestorKind> {
    match role.split('/').next()? {
        "AXWindow" | "AXPopover" | "AXSheet" | "AXDialog" => Some(AncestorKind::Boundary),
        "AXGrid" | "AXOutline" | "AXTable" | "AXList" => Some(AncestorKind::Collection),
        "AXGroup" => Some(AncestorKind::Group),
        _ => None,
    }
}

fn ancestor_path(
    element: AxUiElementRef,
    boundary: Option<AxUiElementRef>,
    config: &WalkConfig,
) -> AncestorPath<OwnedCf> {
    let mut chain = Vec::new();
    let mut current = OwnedCf(unsafe { CFRetain(element) });
    for _ in 0..config.path.tuning.max_ancestor_depth {
        if Instant::now() >= config.deadline {
            break;
        }
        let Some(parent) = copy_attribute(current.0, "AXParent") else {
            break;
        };
        if boundary.is_some_and(|root| unsafe { CFEqual(parent.0, root) != 0 }) {
            break;
        }
        let mut pid = 0;
        if unsafe { AXUIElementGetPid(parent.0, &mut pid) } != AX_SUCCESS
            || pid != config.process_id as libc::pid_t
        {
            break;
        }
        let Ok((role, subrole, protected)) = read_control_roles(parent.0) else {
            break;
        };
        if matches!(role.as_str(), "AXApplication" | "AXWindow")
            || semantic_protected(&role, &subrole, protected)
        {
            break;
        }
        let name = attribute_string(parent.0, "AXTitle")
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                attribute_string(parent.0, "AXDescription").filter(|t| !t.trim().is_empty())
            });
        current = parent.clone();
        chain.push((parent, role, name));
    }
    let mut path = AncestorPath::default();
    for (element, role, name) in chain.into_iter().rev() {
        path = path.extend(element, &role, name.as_deref(), container_kind(&role));
    }
    path
}

fn application_state(pid: u32) -> Option<desk_agent_protocol::computer_use::ApplicationState> {
    autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid as i32];
        if app.is_null() {
            return None;
        }
        Some(
            desk_agent_protocol::computer_use::ApplicationState::from_native_flags(
                msg_send![app, isHidden],
                msg_send![app, isActive],
            ),
        )
    })
}

struct Stage1Meta {
    role: String,
    raw_role: String,
    name: Option<String>,
    native_id: Option<String>,
    is_protected: bool,
    is_collection: bool,
    strings_truncated: bool,
}

fn read_node_stage1(element: AxUiElementRef) -> Result<Stage1Meta, i32> {
    let (raw_role, subrole, is_protected) = match read_control_roles(element) {
        Ok(tuple) => tuple,
        Err(AX_ERROR_INVALID_UI_ELEMENT) => return Err(AX_ERROR_INVALID_UI_ELEMENT),
        Err(_) => ("AXUnknown".into(), String::new(), true),
    };
    let is_protected = semantic_protected(&raw_role, &subrole, is_protected);
    let identifier = attribute_string(element, "AXIdentifier").unwrap_or_default();
    let (role, role_truncated) = bounded_string(if subrole.is_empty() {
        raw_role.clone()
    } else {
        format!("{raw_role}/{subrole}")
    });
    let (name, name_truncated) = if is_protected {
        (None, false)
    } else {
        let raw = attribute_string(element, "AXTitle")
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                attribute_string(element, "AXDescription").filter(|text| !text.trim().is_empty())
            })
            .or_else(|| {
                let label = copy_attribute(element, "AXTitleUIElement")?;
                attribute_string(label.0, "AXValue")
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| {
                        attribute_string(label.0, "AXTitle").filter(|text| !text.trim().is_empty())
                    })
            })
            .or_else(|| {
                attribute_string(element, "AXPlaceholderValue")
                    .filter(|text| !text.trim().is_empty())
            })
            .unwrap_or_default();
        let (value, truncated) = bounded_string(raw);
        ((!value.is_empty()).then_some(value), truncated)
    };
    let is_collection = matches!(raw_role.as_str(), "AXGrid" | "AXOutline" | "AXTable");
    let native_id = (!is_protected && !identifier.is_empty() && identifier.len() <= 512)
        .then_some(identifier.clone());
    Ok(Stage1Meta {
        role,
        raw_role,
        name,
        native_id,
        is_protected,
        is_collection,
        strings_truncated: role_truncated || name_truncated || identifier.len() > 512,
    })
}

fn read_node_stage2(
    element: AxUiElementRef,
    stage1: Stage1Meta,
    fingerprint: String,
    parent_index: Option<u32>,
    collapsed_children: u32,
    ancestor_path: Vec<String>,
    config: &WalkConfig,
) -> (CollectedUiNode, bool) {
    let enabled = enabled_state(element);
    let (value, value_truncated) = if stage1.is_protected {
        (None, false)
    } else {
        let (value, truncated) = bounded_string(
            copy_attribute(element, "AXValue")
                .and_then(|value| native_value_text(value.0))
                .unwrap_or_default(),
        );
        ((!value.is_empty()).then_some(value), truncated)
    };
    let mut supported_actions = Vec::new();
    let mut toggle_state = None;
    if !stage1.is_protected {
        let actions = action_names(element);
        if invoke_name(&actions).is_some() {
            supported_actions.push(UiSemanticActionKind::Invoke);
        }
        if actions.iter().any(|name| name == "AXPress")
            && let Some(state) = attribute_toggle_state(element)
        {
            toggle_state = Some(state);
            supported_actions.push(UiSemanticActionKind::Toggle);
        }
        if attribute_settable(element, "AXSelected") {
            supported_actions.push(UiSemanticActionKind::Select);
        }
        if attribute_settable(element, "AXValue")
            && copy_attribute(element, "AXValue")
                .is_some_and(|value| native_value_supported(value.0))
        {
            supported_actions.push(UiSemanticActionKind::SetValue);
        }
        if attribute_settable(element, "AXFocused") {
            supported_actions.push(UiSemanticActionKind::Focus);
        }
    }
    let (location, window_fingerprint) = read_node_location(element, config);
    (
        CollectedUiNode {
            ancestors: Vec::new(),
            location,
            window_fingerprint,
            is_collection: stage1.is_collection,
            collapsed_children,
            native_id: stage1.native_id,
            parent_index,
            role: stage1.role,
            name: stage1.name,
            value,
            is_protected: stage1.is_protected,
            enabled,
            toggle_state,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            supported_actions,
            ancestor_path,
            fingerprint,
        },
        stage1.strings_truncated || value_truncated,
    )
}

fn text_range_shape(value: &OwnedCf) -> Option<UiTextSelection> {
    use core_foundation::base::CFRange;
    if unsafe {
        CFGetTypeID(value.0) != AXValueGetTypeID() || AXValueGetType(value.0) != AX_VALUE_RANGE_TYPE
    } {
        return None;
    }
    let mut range = CFRange::init(0, 0);
    if !unsafe {
        AXValueGetValue(
            value.0,
            AX_VALUE_RANGE_TYPE,
            (&mut range as *mut CFRange).cast(),
        )
    } || range.location < 0
        || range.length < 0
    {
        return None;
    }
    range.location.checked_add(range.length)?;
    Some(if range.length == 0 {
        UiTextSelection::Caret
    } else {
        UiTextSelection::Range
    })
}

fn observe_selection(
    node: &mut CollectedUiNode,
    exact: bool,
    focused: Option<bool>,
    selected: impl FnOnce() -> Option<bool>,
    range: impl FnOnce() -> Option<OwnedCf>,
) {
    if node.is_protected {
        return;
    }
    node.focused = focused.filter(|value| *value || exact);
    node.selected = selected().filter(|value| *value || exact);
    // A writable AXValue alone does not establish text editability.
    if node.focused == Some(true)
        && matches!(
            node.role.split('/').next(),
            Some("AXTextField" | "AXTextArea" | "AXComboBox")
        )
    {
        node.text_selection = range().as_ref().and_then(text_range_shape);
    }
}

fn collect_focused_element_scoped(
    app_root: AxUiElementRef,
    scoped_window_id: Option<u32>,
    menu_window: Option<&str>,
    config: &WalkConfig,
) -> Result<CollectedUiTree, AgentError> {
    set_messaging_timeout(app_root)?;
    let Some(focused) = copy_attribute(app_root, "AXFocusedUIElement") else {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 0,
            read_bytes: 0,
            truncated: false,
        });
    };
    let mut focused_pid: libc::pid_t = 0;
    if unsafe { AXUIElementGetPid(focused.0, &mut focused_pid) } != AX_SUCCESS
        || focused_pid != config.process_id as libc::pid_t
    {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: false,
        });
    }
    if let Some(target_wid) = scoped_window_id {
        let Some(enclosing) = element_enclosing_window(focused.0) else {
            return Ok(CollectedUiTree {
                focus_node: None,
                application_state: None,
                nodes: Vec::new(),
                visited: 1,
                read_bytes: 0,
                truncated: false,
            });
        };
        if ax_element_window_id(enclosing.0).ok() != Some(target_wid) {
            return Ok(CollectedUiTree {
                focus_node: None,
                application_state: None,
                nodes: Vec::new(),
                visited: 1,
                read_bytes: 0,
                truncated: false,
            });
        }
    }
    let window_boundary = if let Some(target_ref) = menu_window {
        let boundary = retained_element(target_ref, config.process_id, config.process_started_at)?;
        if !element_within_window_boundary(focused.0, boundary.0) {
            return Ok(CollectedUiTree {
                focus_node: None,
                application_state: None,
                nodes: Vec::new(),
                visited: 1,
                read_bytes: 0,
                truncated: false,
            });
        }
        Some(boundary)
    } else {
        None
    };
    if unsafe { AXUIElementSetMessagingTimeout(focused.0, AX_MESSAGE_TIMEOUT_SECONDS) }
        != AX_SUCCESS
    {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: false,
        });
    }
    let Ok(stage1) = read_node_stage1(focused.0) else {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: false,
        });
    };
    if config.scope == UiInspectScope::Menus && !is_menu_role(&stage1.raw_role) {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: false,
        });
    }
    if config.scope == UiInspectScope::Content && is_menu_role(&stage1.raw_role) {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: false,
        });
    }
    let query_target = config
        .query
        .as_ref()
        .and_then(|q| q.element_id.as_deref())
        .and_then(|id| {
            IDENTITIES.with(|store| {
                store
                    .borrow_mut()
                    .get(id, config.process_id, config.process_started_at)
            })
        });
    let id_ok = config.query.as_ref().is_none_or(|q| {
        q.element_id.is_none()
            || query_target
                .as_ref()
                .is_some_and(|target| unsafe { CFEqual(focused.0, target.0) != 0 })
    });
    let query_no_id = config.query.as_ref().map(|q| {
        let mut cloned = q.clone();
        cloned.element_id = None;
        cloned
    });
    let matches = id_ok
        && super::computer_use_broker::ui_query_matches_fields(
            &config.matcher,
            query_no_id.as_ref(),
            &stage1.role,
            stage1.name.as_deref(),
            stage1.native_id.as_deref(),
            None,
        );
    if !matches || config.max_nodes == 0 {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: 0,
            truncated: matches && config.max_nodes == 0,
        });
    }
    let fingerprint = element_identity(focused.0, config)?;
    let (path, ancestors) = ancestor_path(focused.0, window_boundary.as_ref().map(|b| b.0), config)
        .project(config.path.tuning, |parent| {
            element_identity(parent.0, config).ok()
        });
    let (mut node, strings_truncated) =
        read_node_stage2(focused.0, stage1, fingerprint, None, 0, path, config);
    node.ancestors = ancestors;
    observe_selection(
        &mut node,
        false,
        Some(true),
        || attribute_bool(focused.0, "AXSelected"),
        || copy_attribute(focused.0, "AXSelectedTextRange"),
    );
    let read_bytes =
        estimated_node_bytes(&mut node, config.max_bytes).saturating_add(OBJECT_REF_BUDGET);
    if read_bytes > config.max_bytes {
        return Ok(CollectedUiTree {
            focus_node: None,
            application_state: None,
            nodes: Vec::new(),
            visited: 1,
            read_bytes: config.max_bytes.min(read_bytes) as u32,
            truncated: true,
        });
    }
    Ok(CollectedUiTree {
        focus_node: None,
        application_state: None,
        nodes: vec![node],
        visited: 1,
        read_bytes: read_bytes as u32,
        truncated: strings_truncated,
    })
}

fn bfs_collect(
    app_root: AxUiElementRef,
    start_element: OwnedCf,
    is_app_root: bool,
    _ancestor_boundary: Option<AxUiElementRef>,
    config: &WalkConfig,
    state: &mut WalkState,
    output: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    let sampling = super::native_ui_identity::sample_deadline().is_some();
    // Only the exact focused object in this process can match an emitted node.
    let focused = (!sampling && !config.element_only && config.scope != UiInspectScope::Menus)
        .then(|| {
            if !is_app_root {
                set_messaging_timeout(app_root).ok()?;
            }
            copy_attribute(app_root, "AXFocusedUIElement")
        })
        .flatten()
        .filter(|focus| {
            let mut pid = 0;
            unsafe {
                AXUIElementGetPid(focus.0, &mut pid) == AX_SUCCESS
                    && pid == config.process_id as libc::pid_t
            }
        });
    let has_filters = config.query.as_ref().is_some_and(|q| q.has_filters());
    let overview = config.overview && !has_filters && !config.element_only;
    let include_ancestors = config.path.tuning.max_ancestor_depth > 0;
    let query_target = config
        .query
        .as_ref()
        .and_then(|q| q.element_id.as_deref())
        .and_then(|id| {
            IDENTITIES.with(|store| {
                store
                    .borrow_mut()
                    .get(id, config.process_id, config.process_started_at)
            })
        });
    let query_without_id = config.query.as_ref().map(|q| {
        let mut cloned = q.clone();
        cloned.element_id = None;
        cloned
    });

    let mut queue = VecDeque::new();
    if is_app_root && config.scope == UiInspectScope::Menus && !sampling {
        for attr in ["AXMenuBar", "AXExtrasMenuBar"] {
            if let Some(menu_bar) = copy_attribute(app_root, attr) {
                queue.push_back(QueueEntry {
                    element: menu_bar,
                    parent: None,
                    ancestors: AncestorPath::default(),
                    depth: 0,
                    unwrap_used: 0,
                    inside_menu: true,
                    within_window: true,
                });
            }
        }
    } else {
        queue.push_back(QueueEntry {
            element: start_element,
            parent: None,
            ancestors: AncestorPath::default(),
            depth: 0,
            unwrap_used: 0,
            inside_menu: false,
            within_window: config.menu_window.is_none(),
        });
    }

    while let Some(entry) = queue.pop_front() {
        if state.visited >= MAX_BFS_VISITED
            || Instant::now() >= config.deadline
            || output.len() >= config.max_nodes
            || (sampling
                && (state.visited >= config.max_nodes || state.read_bytes >= config.max_bytes))
        {
            state.truncated = true;
            break;
        }
        state.visited += 1;
        if sampling {
            state.read_bytes += 1;
        }
        let timeout_status =
            unsafe { AXUIElementSetMessagingTimeout(entry.element.0, AX_MESSAGE_TIMEOUT_SECONDS) };
        if timeout_status == AX_ERROR_INVALID_UI_ELEMENT {
            state.truncated |= overview;
            continue;
        }
        if timeout_status != AX_SUCCESS {
            state.truncated = true;
            continue;
        }
        let stage1 = match read_node_stage1(entry.element.0) {
            Ok(meta) => meta,
            Err(AX_ERROR_INVALID_UI_ELEMENT) => {
                state.truncated |= overview;
                continue;
            }
            Err(_) => {
                state.truncated = true;
                continue;
            }
        };
        let inside_menu = entry.inside_menu || is_menu_role(&stage1.raw_role);
        if config.scope == UiInspectScope::Content && inside_menu {
            continue;
        }
        let mut within_window = entry.within_window;
        if !within_window && entry.depth == 0 {
            let root_id = element_identity(entry.element.0, config)?;
            if config
                .menu_window
                .as_ref()
                .is_some_and(|target| target == &root_id)
            {
                within_window = true;
                state.found_menu_window = true;
            }
        } else {
            state.found_menu_window |= within_window;
        }
        let selected = config.menu_window.is_none() || within_window;
        let unwrap_anonymous_group = entry.depth > 0
            && overview
            && stage1.raw_role == "AXGroup"
            && stage1.name.is_none()
            && stage1.native_id.is_none()
            && !stage1.is_protected;
        let fold_collection_in_place = overview && entry.depth > 0 && stage1.is_collection;
        let id_ok =
            super::computer_use_broker::ui_target_matches(selected, config.query.as_ref(), |_| {
                query_target
                    .as_ref()
                    .is_some_and(|target| unsafe { CFEqual(entry.element.0, target.0) != 0 })
            });
        let fields_ok = super::computer_use_broker::ui_query_matches_fields(
            &config.matcher,
            query_without_id.as_ref(),
            &stage1.role,
            stage1.name.as_deref(),
            stage1.native_id.as_deref(),
            None,
        );
        let emit = (config.scope != UiInspectScope::Menus || inside_menu)
            && !unwrap_anonymous_group
            && id_ok
            && fields_ok;
        let raw_role_for_children = stage1.raw_role.clone();
        let has_focus = focused
            .as_ref()
            .map(|f| unsafe { CFEqual(f.0, entry.element.0) != 0 });
        let attach = !emit
            && selected
            && config.path.attach_focus
            && has_focus == Some(true)
            && !stage1.is_protected
            && (config.scope != UiInspectScope::Menus || inside_menu);
        let identity = if emit {
            Some(element_identity(entry.element.0, config)?)
        } else if attach {
            element_identity(entry.element.0, config).ok()
        } else {
            None
        };
        let next_ancestors = if include_ancestors && stage1.raw_role != "AXApplication" {
            let kind = (!stage1.is_protected && (entry.depth != 0 || is_app_root))
                .then(|| container_kind(&stage1.role))
                .flatten()
                .filter(|k| *k != AncestorKind::Group || stage1.name.is_some())
                .or_else(|| identity.as_ref().map(|_| AncestorKind::Matched));
            entry.ancestors.extend(
                entry.element.clone(),
                &stage1.role,
                stage1.name.as_deref(),
                kind,
            )
        } else {
            AncestorPath::default()
        };
        let next_parent = if let Some(identity) = identity {
            let collapsed_children = if fold_collection_in_place {
                state.folded_count(ax_children_count(entry.element.0, "AXChildren"))
            } else {
                0
            };
            let parent_index = entry.parent.as_ref().and_then(|(index, _)| *index);
            let path = if !sampling
                && config.element_only
                && entry.depth == 0
                && !stage1.is_protected
                && stage1.raw_role != "AXWindow"
                && config.path.tuning.max_ancestor_depth > 0
                && let Some(window) = element_enclosing_window(entry.element.0)
            {
                ancestor_path(entry.element.0, Some(window.0), config)
            } else {
                entry.ancestors
            };
            let (ancestor_path, ancestors) = path.project(config.path.tuning, |parent| {
                element_identity(parent.0, config).ok()
            });
            let (mut node, strings_truncated) = read_node_stage2(
                entry.element.0,
                stage1,
                identity.clone(),
                parent_index,
                collapsed_children,
                ancestor_path,
                config,
            );
            node.ancestors = ancestors;
            if !sampling && !node.is_protected && Instant::now() < config.deadline {
                let has_focus = if config.element_only {
                    attribute_bool(entry.element.0, "AXFocused")
                } else {
                    has_focus
                };
                observe_selection(
                    &mut node,
                    config.element_only,
                    has_focus,
                    || attribute_bool(entry.element.0, "AXSelected"),
                    || copy_attribute(entry.element.0, "AXSelectedTextRange"),
                );
            }
            if attach {
                if node.focused == Some(true) {
                    node.parent_index = None;
                    state.focus_node = Some(Box::new(node));
                }
                entry.parent
            } else {
                if sampling {
                    state.read_bytes = state
                        .read_bytes
                        .saturating_add(
                            serde_json::to_vec(&node).map_or(config.max_bytes, |data| data.len()),
                        )
                        .min(config.max_bytes);
                    if strings_truncated || state.read_bytes >= config.max_bytes {
                        state.truncated = true;
                        break;
                    }
                }
                let encoded_bytes = if sampling {
                    serde_json::to_vec(&node)
                        .map_or(config.max_bytes.saturating_add(1), |encoded| encoded.len())
                } else {
                    estimated_node_bytes(&mut node, config.max_bytes)
                }
                .saturating_add(OBJECT_REF_BUDGET);
                if !state.charge_node(encoded_bytes, config.max_bytes, strings_truncated) {
                    break;
                }
                let index = output.len() as u32;
                output.push(node);
                Some((Some(index), identity))
            }
        } else {
            entry.parent
        };

        if id_ok && config.element_only {
            state.found_target = true;
            break;
        }
        if fold_collection_in_place {
            continue;
        }
        let next_unwrap = if unwrap_anonymous_group {
            if entry.unwrap_used.saturating_add(1) >= MAX_GROUP_UNWRAP {
                state.truncated = true;
                continue;
            }
            entry.unwrap_used + 1
        } else {
            0
        };
        if entry.depth >= config.max_depth {
            state.depth_boundary(ax_children_count(entry.element.0, "AXChildren"), overview);
            continue;
        }
        let is_scrollable_or_collection = matches!(
            raw_role_for_children.as_str(),
            "AXScrollArea" | "AXTable" | "AXOutline" | "AXGrid" | "AXList" | "AXWebArea"
        );
        let child_arrays: Vec<OwnedCf> = if sampling {
            let Ok(children) = protection_attribute(entry.element.0, "AXChildren", false) else {
                state.truncated = true;
                continue;
            };
            children.into_iter().collect()
        } else if overview {
            // A complete overview must account for all children. An unavailable
            // count cannot certify a visible subset as the full collection.
            match ax_attribute_optional(entry.element.0, "AXChildren") {
                Ok(children) => children.into_iter().collect(),
                Err(_) => {
                    state.truncated = true;
                    continue;
                }
            }
        } else if is_scrollable_or_collection {
            match ax_attribute_optional(entry.element.0, "AXVisibleChildren") {
                Ok(Some(vis)) if unsafe { CFGetTypeID(vis.0) == CFArrayGetTypeID() } => {
                    if has_filters {
                        let mut arrays = vec![vis];
                        if let Some(all) = copy_attribute(entry.element.0, "AXChildren") {
                            arrays.push(all);
                        }
                        arrays
                    } else {
                        copy_attribute(entry.element.0, "AXChildren")
                            .into_iter()
                            .collect()
                    }
                }
                _ => copy_attribute(entry.element.0, "AXChildren")
                    .into_iter()
                    .collect(),
            }
        } else {
            copy_attribute(entry.element.0, "AXChildren")
                .into_iter()
                .collect()
        };
        if child_arrays.is_empty() {
            continue;
        }
        let mut enqueued_visible: Vec<CfTypeRef> = Vec::new();
        for (array_idx, children) in child_arrays.iter().enumerate() {
            if unsafe { CFGetTypeID(children.0) != CFArrayGetTypeID() } {
                state.truncated = true;
                continue;
            }
            let count = unsafe { CFArrayGetCount(children.0) }.max(0) as usize;
            for ordinal in 0..count {
                let child = unsafe { CFArrayGetValueAtIndex(children.0, ordinal as isize) };
                if child.is_null() {
                    state.truncated |= sampling || overview;
                    continue;
                }
                if array_idx == 1
                    && enqueued_visible
                        .iter()
                        .any(|seen| unsafe { CFEqual(*seen, child) != 0 })
                {
                    continue;
                }
                if queue.len() >= MAX_BFS_QUEUE {
                    state.truncated = true;
                    break;
                }
                if child_arrays.len() > 1 && array_idx == 0 {
                    enqueued_visible.push(child);
                }
                queue.push_back(QueueEntry {
                    element: OwnedCf(unsafe { CFRetain(child) }),
                    parent: next_parent.clone(),
                    ancestors: next_ancestors.clone(),
                    depth: entry.depth + 1,
                    unwrap_used: next_unwrap,
                    inside_menu,
                    within_window,
                });
            }
        }
    }
    Ok(())
}

fn pixel_visible_bounds(
    rect: CGRect,
    window: CGRect,
) -> Option<desk_agent_protocol::computer_use::UiNodeBounds> {
    use desk_agent_protocol::computer_use::UiNodeBounds;
    if ![
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
        window.origin.x,
        window.origin.y,
        window.size.width,
        window.size.height,
    ]
    .iter()
    .all(|v| v.is_finite())
        || rect.size.width <= 0.0
        || rect.size.height <= 0.0
        || window.size.width <= 0.0
        || window.size.height <= 0.0
    {
        return None;
    }
    let width = window.size.width.ceil();
    let height = window.size.height.ceil();
    let x = ((rect.origin.x - window.origin.x) * width / window.size.width)
        .floor()
        .clamp(0.0, width) as u32;
    let y = ((rect.origin.y - window.origin.y) * height / window.size.height)
        .floor()
        .clamp(0.0, height) as u32;
    let right = ((rect.origin.x + rect.size.width - window.origin.x) * width / window.size.width)
        .ceil()
        .clamp(0.0, width) as u32;
    let bottom = ((rect.origin.y + rect.size.height - window.origin.y) * height
        / window.size.height)
        .ceil()
        .clamp(0.0, height) as u32;
    (right > x && bottom > y).then_some(UiNodeBounds {
        x,
        y,
        width: right.saturating_sub(x),
        height: bottom.saturating_sub(y),
    })
}

fn read_node_location(
    element: AxUiElementRef,
    config: &WalkConfig,
) -> (
    desk_agent_protocol::computer_use::UiNodeLocation,
    Option<String>,
) {
    use desk_agent_protocol::computer_use::{UiLocationStatus, UiNodeLocation};
    let mut location = UiNodeLocation::default();
    let window = if attribute_string(element, "AXRole").as_deref() == Some("AXWindow") {
        Some(OwnedCf(unsafe { CFRetain(element) }))
    } else {
        copy_attribute(element, "AXWindow")
    };
    let Some(window) = window else {
        return (location, None);
    };
    let fingerprint = element_identity(window.0, config).ok();
    let Some(id) = fingerprint.as_deref() else {
        return (location, None);
    };
    if super::native_ui_identity::sample_deadline().is_none() {
        IDENTITIES.with(|store| {
            store.borrow_mut().bind_window(id, || {
                let mut pid = 0;
                if unsafe { AXUIElementGetPid(window.0, &mut pid) } != AX_SUCCESS
                    || pid as u32 != config.process_id
                {
                    return None;
                }
                ax_element_window_id(window.0).ok().map(|wid| wid as isize)
            });
        });
    }
    let Some(window_rect) = protection_bounds(window.0) else {
        return (location, fingerprint);
    };
    if attribute_bool(window.0, "AXMinimized") == Some(true)
        || attribute_bool(window.0, "AXHidden") == Some(true)
    {
        location.status = UiLocationStatus::Hidden;
        return (location, fingerprint);
    }
    let Some(mut rect) = protection_bounds(element) else {
        return (location, fingerprint);
    };
    let mut current = Some(OwnedCf(unsafe { CFRetain(element) }));
    let mut reached_window = false;
    for _ in 0..32 {
        if Instant::now() >= config.deadline {
            return (location, fingerprint);
        }
        let Some(node) = current else {
            break;
        };
        if attribute_bool(node.0, "AXHidden") == Some(true) {
            location.status = UiLocationStatus::Hidden;
            return (location, fingerprint);
        }
        if node.same_element(&window) {
            reached_window = true;
            break;
        }
        if attribute_string(node.0, "AXRole").as_deref() == Some("AXScrollArea") {
            let Some(clip) = protection_bounds(node.0) else {
                return (location, fingerprint);
            };
            rect = clip_protection_bounds(rect, Some(clip));
        }
        current = copy_attribute(node.0, "AXParent");
    }
    if !reached_window {
        return (location, fingerprint);
    }
    rect = clip_protection_bounds(rect, Some(window_rect));
    if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        location.status = UiLocationStatus::OutsideVisibleArea;
        return (location, fingerprint);
    }
    location.bounds = pixel_visible_bounds(rect, window_rect);
    if location.bounds.is_some() {
        location.status = UiLocationStatus::Available;
    }
    (location, fingerprint)
}

pub(super) fn is_blocked_credential_process(image_or_name: &str) -> bool {
    super::computer_use_broker::screen_capture_application_blocked(image_or_name)
}

pub(super) fn include_onscreen_window(layer: i64, alpha: f64, width: f64, height: f64) -> bool {
    (0..1000).contains(&layer)
        && !matches!(layer, 20 | 24 | 25)
        && alpha.is_finite()
        && alpha > 0.0
        && width.is_finite()
        && height.is_finite()
        && width >= 16.0
        && height >= 16.0
}

pub(super) fn should_include_running_application(
    activation_policy: isize,
    image_path: &str,
    has_onscreen_window: bool,
) -> bool {
    if is_blocked_credential_process(image_path) {
        return false;
    }
    activation_policy == 0 || has_onscreen_window
}

#[derive(Debug, Clone)]
pub(super) struct OnscreenWindowInfo {
    pub(super) window_id: u32,
    pub(super) owner_pid: u32,
    pub(super) layer: i64,
    pub(super) alpha: f64,
    pub(super) bounds: CGRect,
    pub(super) window_title: Option<String>,
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_owned());
    }
    let mut end = 0;
    for (idx, ch) in trimmed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    (end > 0).then(|| trimmed[..end].to_owned())
}

fn scoped_window_title_for_non_regular(
    pid: u32,
    wid: u32,
    cg_title: Option<&str>,
) -> Option<String> {
    if let Some(title) = cg_title.and_then(|t| truncate_utf8_bytes(t, MAX_WINDOW_TITLE_BYTES)) {
        return Some(title);
    }
    if !crate::macos_permissions::probe().accessibility {
        return None;
    }
    let app = unsafe { AXUIElementCreateApplication(pid as libc::pid_t) };
    if app.is_null() {
        return None;
    }
    let app = OwnedCf(app);
    let win = find_unique_scoped_ax_window(app.0, wid).ok()?;
    let subrole = ax_attribute_optional(win.0, "AXSubrole")
        .ok()
        .flatten()
        .and_then(|value| cf_string(value.0));
    if !matches!(subrole.as_deref(), Some("AXSystemDialog" | "AXDialog")) {
        return None;
    }
    attribute_string(win.0, "AXTitle")
        .and_then(|title| truncate_utf8_bytes(&title, MAX_WINDOW_TITLE_BYTES))
}

fn evaluate_credential_window_record(
    layer: Option<i64>,
    alpha: Option<f64>,
    bounds: Option<CGRect>,
    owner_pid: Option<i64>,
    owner_name: Option<&str>,
    resolve_pid_path: impl FnOnce(u32) -> Option<String>,
) -> Result<bool, AgentError> {
    let layer = layer.ok_or_else(|| protection_scan_error("CGWindow missing kCGWindowLayer"))?;
    let alpha = alpha
        .filter(|value| value.is_finite())
        .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowAlpha"))?;
    let bounds = bounds
        .filter(|rect| {
            [
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ]
            .iter()
            .all(|v| v.is_finite())
        })
        .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowBounds"))?;
    let owner_pid = owner_pid
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|&pid| pid > 0)
        .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowOwnerPID"))?;
    if layer < 0 || alpha <= 0.0 || bounds.size.width < 1.0 || bounds.size.height < 1.0 {
        return Ok(false);
    }
    let owner_name = owner_name.map(str::trim).filter(|name| !name.is_empty());
    if owner_name.is_some_and(is_blocked_credential_process) {
        return Ok(true);
    }
    if let Some(path) = resolve_pid_path(owner_pid) {
        return Ok(is_blocked_credential_process(&path));
    }
    if owner_name.is_some() {
        return Ok(false);
    }
    Err(protection_scan_error(
        "cannot identify owner process for visible on-screen window",
    ))
}

fn pid_executable_path(process_id: u32) -> Option<String> {
    if let Ok(path) = libproc::proc_pid::pidpath(process_id as i32)
        && !path.is_empty()
    {
        return Some(path);
    }
    autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: process_id as i32
        ];
        if app.is_null() {
            return None;
        }
        let executable_url: *mut AnyObject = msg_send![app, executableURL];
        if executable_url.is_null() {
            return None;
        }
        let path: *mut AnyObject = msg_send![executable_url, path];
        if path.is_null() {
            return None;
        }
        let utf8: *const c_char = msg_send![path, UTF8String];
        (!utf8.is_null()).then(|| CStr::from_ptr(utf8).to_string_lossy().into_owned())
    })
}

type CgWindowRowFields = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
    Option<CGRect>,
    Option<String>,
    Option<String>,
);

fn read_cg_window_row_fields(row: CfTypeRef) -> CgWindowRowFields {
    if row.is_null() {
        return (None, None, None, None, None, None, None);
    }
    let get = |key: &str| -> CfTypeRef {
        let Some(k) = create_string(key) else {
            return std::ptr::null();
        };
        unsafe { CFDictionaryGetValue(row, k.0) }
    };
    let num_i64 = |key: &str| -> Option<i64> {
        let v = get(key);
        if v.is_null() || unsafe { CFGetTypeID(v) } != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        let mut n = 0_i64;
        unsafe { CFNumberGetValue(v, CF_NUMBER_SINT64_TYPE, (&mut n as *mut i64).cast()) }
            .then_some(n)
    };
    let num_f64 = |key: &str| -> Option<f64> {
        let v = get(key);
        if v.is_null() || unsafe { CFGetTypeID(v) } != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        let mut n = 0.0_f64;
        unsafe { CFNumberGetValue(v, CF_NUMBER_DOUBLE_TYPE, (&mut n as *mut f64).cast()) }
            .then_some(n)
    };
    let bounds_val = get("kCGWindowBounds");
    let mut rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 0.0));
    let bounds = (!bounds_val.is_null()
        && unsafe { CGRectMakeWithDictionaryRepresentation(bounds_val, &mut rect) })
    .then_some(rect);
    let owner_name = cf_string(get("kCGWindowOwnerName"));
    let window_title = cf_string(get("kCGWindowName"));
    (
        num_i64("kCGWindowNumber"),
        num_i64("kCGWindowOwnerPID"),
        num_i64("kCGWindowLayer"),
        num_f64("kCGWindowAlpha"),
        bounds,
        owner_name,
        window_title,
    )
}

pub(super) fn onscreen_window_list() -> Result<Vec<OnscreenWindowInfo>, AgentError> {
    let list =
        OwnedCf(unsafe { CGWindowListCopyWindowInfo(CG_WINDOW_LIST_ON_SCREEN_EXCLUDE_DESKTOP, 0) });
    if list.0.is_null() || unsafe { CFGetTypeID(list.0) != CFArrayGetTypeID() } {
        return Err(protection_scan_error(
            "CoreGraphics on-screen window list is unavailable",
        ));
    }
    let count = unsafe { CFArrayGetCount(list.0) }.max(0);
    let mut windows = Vec::with_capacity(count as usize);
    for i in 0..count {
        let row = unsafe { CFArrayGetValueAtIndex(list.0, i) };
        let (win_num, owner_pid, layer, alpha, bounds, _, window_title) =
            read_cg_window_row_fields(row);
        let window_id = win_num
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowNumber"))?;
        let owner_pid = owner_pid
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowOwnerPID"))?;
        let layer =
            layer.ok_or_else(|| protection_scan_error("CGWindow missing kCGWindowLayer"))?;
        let alpha = alpha
            .filter(|v| v.is_finite())
            .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowAlpha"))?;
        let bounds = bounds
            .filter(|rect| {
                [
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                ]
                .iter()
                .all(|v| v.is_finite())
            })
            .ok_or_else(|| protection_scan_error("CGWindow missing valid kCGWindowBounds"))?;
        windows.push(OnscreenWindowInfo {
            window_id,
            owner_pid,
            layer,
            alpha,
            bounds,
            window_title,
        });
    }
    Ok(windows)
}

pub(super) fn has_visible_blocked_credential_window() -> Result<bool, AgentError> {
    let list =
        OwnedCf(unsafe { CGWindowListCopyWindowInfo(CG_WINDOW_LIST_ON_SCREEN_EXCLUDE_DESKTOP, 0) });
    if list.0.is_null() || unsafe { CFGetTypeID(list.0) != CFArrayGetTypeID() } {
        return Err(protection_scan_error(
            "CoreGraphics on-screen window list is unavailable",
        ));
    }
    let count = unsafe { CFArrayGetCount(list.0) }.max(0);
    for i in 0..count {
        let row = unsafe { CFArrayGetValueAtIndex(list.0, i) };
        let (_, owner_pid, layer, alpha, bounds, owner_name, _) = read_cg_window_row_fields(row);
        if evaluate_credential_window_record(
            layer,
            alpha,
            bounds,
            owner_pid,
            owner_name.as_deref(),
            pid_executable_path,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

type AxGetWindowFn = unsafe extern "C" fn(AxUiElementRef, *mut u32) -> i32;

pub(super) fn ax_element_window_id(element: AxUiElementRef) -> Result<u32, AgentError> {
    static FN_PTR: std::sync::OnceLock<Option<AxGetWindowFn>> = std::sync::OnceLock::new();
    let func = FN_PTR.get_or_init(|| {
        let sym = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr()) };
        if sym.is_null() {
            None
        } else {
            // SAFETY: `_AXUIElementGetWindow` has signature
            // `AXError (*)(AXUIElementRef, CGWindowID *)`.
            Some(unsafe { std::mem::transmute::<*mut c_void, AxGetWindowFn>(sym) })
        }
    });
    let Some(func) = func else {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "macOS native window binding symbol is unavailable",
            false,
        ));
    };
    let mut wid: u32 = 0;
    let status = unsafe { func(element, &mut wid) };
    if status == AX_SUCCESS && wid != 0 {
        Ok(wid)
    } else {
        Err(failure(
            AgentErrorKind::SessionUnavailable,
            "cannot resolve native window identifier for the selected UI element",
            true,
        ))
    }
}

pub(super) fn element_enclosing_window(element: AxUiElementRef) -> Option<OwnedCf> {
    if attribute_string(element, "AXRole").as_deref() == Some("AXWindow") {
        Some(OwnedCf(unsafe { CFRetain(element) }))
    } else {
        copy_attribute(element, "AXWindow")
    }
}

fn find_unique_scoped_ax_window(
    app_element: AxUiElementRef,
    target_wid: u32,
) -> Result<OwnedCf, AgentError> {
    set_messaging_timeout(app_element)?;
    let windows = copy_attribute(app_element, "AXWindows").ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "the selected non-Regular macOS application exposes no AXWindows",
            true,
        )
    })?;
    if unsafe { CFGetTypeID(windows.0) != CFArrayGetTypeID() } {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected macOS application returned invalid AXWindows",
            true,
        ));
    }
    let count = unsafe { CFArrayGetCount(windows.0) }.max(0);
    let mut matches = Vec::new();
    for index in 0..count {
        let win = unsafe { CFArrayGetValueAtIndex(windows.0, index) };
        if win.is_null() {
            continue;
        }
        if ax_element_window_id(win).ok() == Some(target_wid) {
            matches.push(OwnedCf(unsafe { CFRetain(win) }));
        }
    }
    if matches.len() != 1 {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "cannot uniquely bind the selected scoped macOS window in Accessibility",
            true,
        ));
    }
    Ok(matches.into_iter().next().expect("checked len == 1"))
}

#[cfg(test)]
pub(super) fn application_by_pid(process_id: u32) -> Result<ObservedApplication, AgentError> {
    application_by_pid_scoped(process_id, None)
}

pub(super) fn application_by_pid_scoped(
    process_id: u32,
    scoped_window_id: Option<u32>,
) -> Result<ObservedApplication, AgentError> {
    let onscreen = if scoped_window_id.is_some() {
        Some(onscreen_window_list()?)
    } else {
        None
    };
    autoreleasepool(|_| unsafe {
        let application: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: process_id as i32
        ];
        application_identity_with_scope(application, scoped_window_id, onscreen.as_deref())
    })
}

pub(super) fn application_display_metadata(
    pid: u32,
) -> Option<(String, desk_agent_protocol::computer_use::ApplicationState)> {
    autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid as i32];
        if app.is_null() {
            return None;
        }
        let name: *mut AnyObject = msg_send![app, localizedName];
        if name.is_null() {
            return None;
        }
        let bytes: *const c_char = msg_send![name, UTF8String];
        if bytes.is_null() {
            None
        } else {
            Some((
                std::ffi::CStr::from_ptr(bytes)
                    .to_string_lossy()
                    .into_owned(),
                desk_agent_protocol::computer_use::ApplicationState::from_native_flags(
                    msg_send![app, isHidden],
                    msg_send![app, isActive],
                ),
            ))
        }
    })
}

/// Metadata only: do not traverse the AX trees of unselected applications.
pub(super) fn running_applications() -> Result<Vec<ObservedApplication>, AgentError> {
    let windows = onscreen_window_list()?;
    let mut windows_by_pid: std::collections::HashMap<u32, Vec<(u32, Option<String>)>> =
        std::collections::HashMap::new();
    for win in &windows {
        if include_onscreen_window(
            win.layer,
            win.alpha,
            win.bounds.size.width,
            win.bounds.size.height,
        ) {
            let list = windows_by_pid.entry(win.owner_pid).or_default();
            if !list.iter().any(|(id, _)| *id == win.window_id) {
                list.push((win.window_id, win.window_title.clone()));
            }
        }
    }
    autoreleasepool(|_| unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let applications: *mut AnyObject = msg_send![workspace, runningApplications];
        if applications.is_null() {
            return Ok(Vec::new());
        }
        let count: usize = msg_send![applications, count];
        let mut result = Vec::new();
        for index in 0..count.min(4096) {
            let application: *mut AnyObject = msg_send![applications, objectAtIndex: index];
            if application.is_null() {
                continue;
            }
            let activation_policy: isize = msg_send![application, activationPolicy];
            let Ok((process_id, image_path, started_at)) = raw_application_identity(application)
            else {
                continue;
            };
            let visible_wids = windows_by_pid
                .get(&process_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if !should_include_running_application(
                activation_policy,
                &image_path,
                !visible_wids.is_empty(),
            ) {
                continue;
            }
            if activation_policy == 0 {
                result.push(ObservedApplication {
                    window_handle: 0,
                    scoped_window_id: None,
                    window_title: None,
                    process_id,
                    image_path,
                    process_started_at: Some(started_at),
                });
            } else {
                for (wid, cg_title) in visible_wids {
                    let window_title =
                        scoped_window_title_for_non_regular(process_id, *wid, cg_title.as_deref());
                    result.push(ObservedApplication {
                        window_handle: 0,
                        scoped_window_id: Some(*wid),
                        window_title,
                        process_id,
                        image_path: image_path.clone(),
                        process_started_at: Some(started_at),
                    });
                }
            }
        }
        result.sort_by(|a, b| {
            (&a.image_path, a.process_id, a.scoped_window_id).cmp(&(
                &b.image_path,
                b.process_id,
                b.scoped_window_id,
            ))
        });
        Ok(result)
    })
}

pub(super) fn frontmost_application() -> Result<ObservedApplication, AgentError> {
    let onscreen = onscreen_window_list()?;
    autoreleasepool(|_| unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let application: *mut AnyObject = msg_send![workspace, frontmostApplication];
        application_identity_from_frontmost(application, &onscreen)
    })
}

unsafe fn raw_application_identity(
    application: *mut AnyObject,
) -> Result<(u32, String, u64), AgentError> {
    if application.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected macOS application is no longer running",
            true,
        ));
    }
    // SAFETY: callers keep the NSRunningApplication alive inside an autorelease pool.
    unsafe {
        let terminated: bool = msg_send![application, isTerminated];
        let process_id: i32 = msg_send![application, processIdentifier];
        let executable_url: *mut AnyObject = msg_send![application, executableURL];
        if terminated || process_id <= 0 || executable_url.is_null() {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "cannot resolve the macOS application identity",
                true,
            ));
        }
        let path: *mut AnyObject = msg_send![executable_url, path];
        let utf8: *const c_char = msg_send![path, UTF8String];
        if utf8.is_null() {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "cannot resolve the macOS application path",
                true,
            ));
        }
        let pid = process_id as u32;
        let image_path = CStr::from_ptr(utf8).to_string_lossy().into_owned();
        let started_at = process_start(pid)?;
        Ok((pid, image_path, started_at))
    }
}

unsafe fn application_identity_with_scope(
    application: *mut AnyObject,
    scoped_window_id: Option<u32>,
    onscreen: Option<&[OnscreenWindowInfo]>,
) -> Result<ObservedApplication, AgentError> {
    let (pid, image_path, started_at) = unsafe { raw_application_identity(application)? };
    if is_blocked_credential_process(&image_path) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "the selected macOS application is blocked for Computer Use",
            false,
        ));
    }
    let activation_policy: isize = unsafe { msg_send![application, activationPolicy] };
    if activation_policy == 0 {
        if scoped_window_id.is_some() {
            return Err(failure(
                AgentErrorKind::InvalidInput,
                "a scoped window reference is valid only for non-Regular macOS applications",
                false,
            ));
        }
        return Ok(ObservedApplication {
            window_handle: 0,
            scoped_window_id: None,
            window_title: None,
            process_id: pid,
            image_path,
            process_started_at: Some(started_at),
        });
    }
    let Some(target_wid) = scoped_window_id else {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "non-Regular macOS applications require a single scoped window reference",
            false,
        ));
    };
    let visible = onscreen.and_then(|windows| {
        windows.iter().find(|w| {
            w.owner_pid == pid
                && w.window_id == target_wid
                && include_onscreen_window(
                    w.layer,
                    w.alpha,
                    w.bounds.size.width,
                    w.bounds.size.height,
                )
        })
    });
    let Some(visible_win) = visible else {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected scoped macOS window is no longer visible",
            true,
        ));
    };
    Ok(ObservedApplication {
        window_handle: 0,
        scoped_window_id: Some(target_wid),
        window_title: scoped_window_title_for_non_regular(
            pid,
            target_wid,
            visible_win.window_title.as_deref(),
        ),
        process_id: pid,
        image_path,
        process_started_at: Some(started_at),
    })
}

unsafe fn application_identity_from_frontmost(
    application: *mut AnyObject,
    onscreen: &[OnscreenWindowInfo],
) -> Result<ObservedApplication, AgentError> {
    let (pid, image_path, started_at) = unsafe { raw_application_identity(application)? };
    if is_blocked_credential_process(&image_path) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "the foreground macOS application is blocked for Computer Use",
            false,
        ));
    }
    let activation_policy: isize = unsafe { msg_send![application, activationPolicy] };
    if activation_policy == 0 {
        return Ok(ObservedApplication {
            window_handle: 0,
            scoped_window_id: None,
            window_title: None,
            process_id: pid,
            image_path,
            process_started_at: Some(started_at),
        });
    }
    let mut visible_wids: Vec<&OnscreenWindowInfo> = Vec::new();
    for w in onscreen {
        if w.owner_pid == pid
            && include_onscreen_window(w.layer, w.alpha, w.bounds.size.width, w.bounds.size.height)
            && !visible_wids
                .iter()
                .any(|existing| existing.window_id == w.window_id)
        {
            visible_wids.push(w);
        }
    }
    if visible_wids.len() != 1 {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the foreground non-Regular macOS application does not expose a single uniquely bindable window; inspect the session catalog to select a dialog window",
            true,
        ));
    }
    let win = visible_wids[0];
    Ok(ObservedApplication {
        window_handle: 0,
        scoped_window_id: Some(win.window_id),
        window_title: scoped_window_title_for_non_regular(
            pid,
            win.window_id,
            win.window_title.as_deref(),
        ),
        process_id: pid,
        image_path,
        process_started_at: Some(started_at),
    })
}

pub(super) fn copy_attribute(element: AxUiElementRef, attribute: &str) -> Option<OwnedCf> {
    let attribute = create_string(attribute)?;
    let mut value = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &mut value) };
    (status == AX_SUCCESS && !value.is_null()).then_some(OwnedCf(value))
}

pub(super) fn attribute_string(element: AxUiElementRef, attribute: &str) -> Option<String> {
    let value = copy_attribute(element, attribute)?;
    cf_string(value.0)
}

const CF_DATE_UNIX_OFFSET: f64 = 978_307_200.0;

fn native_value_supported(value: CfTypeRef) -> bool {
    let kind = unsafe { CFGetTypeID(value) };
    kind == unsafe { CFStringGetTypeID() }
        || kind == unsafe { CFDateGetTypeID() }
        || kind == unsafe { CFNumberGetTypeID() }
}

fn native_date(value: CfTypeRef) -> Option<jiff::ZonedDateTime> {
    let seconds = unsafe { CFDateGetAbsoluteTime(value) } + CF_DATE_UNIX_OFFSET;
    if !seconds.is_finite() {
        return None;
    }
    jiff::Timestamp::from_millisecond((seconds * 1000.0) as i64)
        .ok()
        .map(|at| at.to_zoned_datetime(jiff::tz::TimeZone::system()))
}

fn native_value_text(value: CfTypeRef) -> Option<String> {
    let kind = unsafe { CFGetTypeID(value) };
    if kind == unsafe { CFDateGetTypeID() } {
        return native_date(value)
            .map(|at| desk_utils::datetime::rfc3339_at(at.timestamp(), at.offset()));
    }
    if kind == unsafe { CFNumberGetTypeID() } {
        let mut number = 0.0_f64;
        return (unsafe {
            CFNumberGetValue(
                value,
                CF_NUMBER_DOUBLE_TYPE,
                std::ptr::addr_of_mut!(number).cast(),
            )
        } && number.is_finite())
        .then(|| number.to_string());
    }
    cf_string(value)
}

fn parse_native_date(value: &str, current: jiff::ZonedDateTime) -> Option<jiff::ZonedDateTime> {
    let zone = current.time_zone();
    if let Ok(at) = desk_utils::datetime::parse_rfc3339(value) {
        return Some(at.to_zoned_datetime(zone.clone()));
    }
    let local = if let Ok(date) = jiff::civil::Date::strptime("%Y-%m-%d", value) {
        current.time().to_datetime(date)
    } else {
        let time = jiff::civil::Time::strptime("%H:%M:%S", value)
            .or_else(|_| jiff::civil::Time::strptime("%H:%M", value))
            .ok()?;
        time.to_datetime(current.date())
    };
    zone.to_ambiguous_zoned_datetime(local).unambiguous().ok()
}

fn encode_native_value(current: CfTypeRef, value: &str) -> Result<OwnedCf, AgentError> {
    let invalid = || {
        failure(
            AgentErrorKind::InvalidInput,
            "Invalid native AXValue. Strings require text; numbers require a finite decimal; dates require RFC3339 with offset, YYYY-MM-DD (preserves local time), or HH:MM[:SS] (preserves local date). No write was attempted. Read the current UI value before correcting the input.",
            false,
        )
    };
    let kind = unsafe { CFGetTypeID(current) };
    if kind == unsafe { CFStringGetTypeID() } {
        return create_string(value).ok_or_else(invalid);
    }
    let native = if kind == unsafe { CFDateGetTypeID() } {
        let at = parse_native_date(value, native_date(current).ok_or_else(invalid)?)
            .ok_or_else(invalid)?;
        unsafe {
            CFDateCreate(
                std::ptr::null(),
                desk_utils::datetime::unix_millis(at.timestamp()) as f64 / 1000.0
                    - CF_DATE_UNIX_OFFSET,
            )
        }
    } else if kind == unsafe { CFNumberGetTypeID() } {
        let number: f64 = value.parse().map_err(|_| invalid())?;
        if !number.is_finite() {
            return Err(invalid());
        }
        unsafe {
            CFNumberCreate(
                std::ptr::null(),
                CF_NUMBER_DOUBLE_TYPE,
                std::ptr::addr_of!(number).cast(),
            )
        }
    } else {
        return Err(invalid());
    };
    if native.is_null() {
        return Err(invalid());
    }
    Ok(OwnedCf(native))
}

fn native_value_matches(expected: CfTypeRef, actual: CfTypeRef) -> Option<bool> {
    let kind = unsafe { CFGetTypeID(expected) };
    if kind != unsafe { CFGetTypeID(actual) } {
        return None;
    }
    if kind == unsafe { CFStringGetTypeID() } {
        use core_foundation::{base::CFRange, string::CFStringGetCharacters};
        let length = unsafe { CFStringGetLength(expected) };
        if length != unsafe { CFStringGetLength(actual) } {
            return Some(false);
        }
        // Both strings now fit in the bounded write size, including embedded NULs.
        let units = |value: CfTypeRef| {
            let mut text = vec![0u16; length as usize];
            if length > 0 {
                unsafe {
                    CFStringGetCharacters(value.cast(), CFRange::init(0, length), text.as_mut_ptr())
                };
            }
            text
        };
        return Some(units(expected) == units(actual));
    }
    let number = |value| {
        let mut number = 0.0_f64;
        if kind == unsafe { CFNumberGetTypeID() } {
            if !unsafe {
                CFNumberGetValue(
                    value,
                    CF_NUMBER_DOUBLE_TYPE,
                    std::ptr::addr_of_mut!(number).cast(),
                )
            } {
                return None;
            }
        } else if kind == unsafe { CFDateGetTypeID() } {
            number = unsafe { CFDateGetAbsoluteTime(value) };
        } else {
            return None;
        }
        number.is_finite().then_some(number)
    };
    Some(number(expected)? == number(actual)?)
}

fn classify_enabled(status: i32, value: Option<bool>) -> UiEnabledState {
    match status {
        AX_SUCCESS => value.map_or(UiEnabledState::Unknown, UiEnabledState::from_bool),
        -25205 => UiEnabledState::Unsupported,
        _ => UiEnabledState::Unknown,
    }
}

fn enabled_state(element: AxUiElementRef) -> UiEnabledState {
    let Some(attribute) = create_string("AXEnabled") else {
        return UiEnabledState::Unknown;
    };
    let mut raw = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &mut raw) };
    let value = OwnedCf(raw);
    let flag = (status == AX_SUCCESS
        && !value.0.is_null()
        && unsafe { CFGetTypeID(value.0) == CFBooleanGetTypeID() })
    .then(|| unsafe { CFBooleanGetValue(value.0) });
    classify_enabled(status, flag)
}

fn attribute_bool(element: AxUiElementRef, attribute: &str) -> Option<bool> {
    let value = copy_attribute(element, attribute)?;
    if unsafe { CFGetTypeID(value.0) } != unsafe { CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(value.0) })
}

fn attribute_point(element: AxUiElementRef, attribute: &str) -> Option<CGPoint> {
    let value = copy_attribute(element, attribute)?;
    decode_ax_point(value.0)
}

fn decode_ax_point(value: CfTypeRef) -> Option<CGPoint> {
    if value.is_null()
        || unsafe { CFGetTypeID(value) } != unsafe { AXValueGetTypeID() }
        || unsafe { AXValueGetType(value) } != AX_VALUE_CGPOINT_TYPE
    {
        return None;
    }
    let mut point = CGPoint::default();
    unsafe {
        AXValueGetValue(
            value,
            AX_VALUE_CGPOINT_TYPE,
            (&mut point as *mut CGPoint).cast(),
        )
    }
    .then_some(point)
}

fn attribute_size(element: AxUiElementRef, attribute: &str) -> Option<CGSize> {
    let value = copy_attribute(element, attribute)?;
    decode_ax_size(value.0)
}

fn decode_ax_size(value: CfTypeRef) -> Option<CGSize> {
    if value.is_null()
        || unsafe { CFGetTypeID(value) } != unsafe { AXValueGetTypeID() }
        || unsafe { AXValueGetType(value) } != AX_VALUE_CGSIZE_TYPE
    {
        return None;
    }
    let mut size = CGSize::default();
    unsafe {
        AXValueGetValue(
            value,
            AX_VALUE_CGSIZE_TYPE,
            (&mut size as *mut CGSize).cast(),
        )
    }
    .then_some(size)
}

fn attribute_toggle_state(element: AxUiElementRef) -> Option<bool> {
    let value = copy_attribute(element, "AXValue")?;
    let type_id = unsafe { CFGetTypeID(value.0) };
    if type_id == unsafe { CFBooleanGetTypeID() } {
        return Some(unsafe { CFBooleanGetValue(value.0) });
    }
    if type_id != unsafe { CFNumberGetTypeID() } {
        return None;
    }
    let mut number = 0_i64;
    if unsafe {
        CFNumberGetValue(
            value.0,
            CF_NUMBER_SINT64_TYPE,
            std::ptr::addr_of_mut!(number).cast(),
        )
    } {
        toggle_state_from_number(number)
    } else {
        None
    }
}

fn toggle_state_from_number(number: i64) -> Option<bool> {
    match number {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn attribute_settable(element: AxUiElementRef, attribute: &str) -> bool {
    let Some(attribute) = create_string(attribute) else {
        return false;
    };
    let mut settable = false;
    (unsafe { AXUIElementIsAttributeSettable(element, attribute.0, &mut settable) } == AX_SUCCESS)
        && settable
}

fn perform_action(element: AxUiElementRef, action: &str) -> Result<(), AgentError> {
    let action = create_string(action).ok_or_else(|| {
        failure(
            AgentErrorKind::Internal,
            "cannot encode the Accessibility action name",
            false,
        )
    })?;
    mutation_with_timeout(element, "AXUIElementPerformAction", || unsafe {
        AXUIElementPerformAction(element, action.0)
    })
}

fn mutation_with_timeout(
    element: AxUiElementRef,
    operation: &str,
    mutate: impl FnOnce() -> i32,
) -> Result<(), AgentError> {
    if unsafe { AXUIElementSetMessagingTimeout(element, AX_ACTION_TIMEOUT_SECONDS) } != AX_SUCCESS {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "cannot configure Accessibility action timeout; action was not invoked",
            false,
        ));
    }
    let started = Instant::now();
    let status = mutate();
    let elapsed_ms = started.elapsed().as_millis();
    log::info!(
        "[accessibility-action] operation={operation} status={status} elapsed_ms={elapsed_ms} timeout_seconds={AX_ACTION_TIMEOUT_SECONDS}"
    );
    accessibility_mutation_status(
        status,
        &format!(
            "{operation} (elapsed_ms={elapsed_ms}, timeout_seconds={AX_ACTION_TIMEOUT_SECONDS})"
        ),
    )
}

// A nonzero native return is not proof that a mutation had no effect.
fn accessibility_mutation_status(status: i32, operation: &str) -> Result<(), AgentError> {
    if status == AX_SUCCESS {
        return Ok(());
    }
    let label = match status {
        -25200 => "failure",
        -25201 => "illegal_argument",
        -25202 => "invalid_ui_element",
        -25204 => "cannot_complete",
        -25206 => "action_unsupported",
        -25211 => "api_disabled",
        _ => "native_error",
    };
    Err(failure(
        AgentErrorKind::Internal,
        &format!(
            "{operation} returned AXError {status} ({label}); the operation may have taken effect. Do not retry automatically; inspect the current UI to verify the result."
        ),
        false,
    ))
}

pub(super) fn set_messaging_timeout(element: AxUiElementRef) -> Result<(), AgentError> {
    if unsafe { AXUIElementSetMessagingTimeout(element, AX_MESSAGE_TIMEOUT_SECONDS) } == AX_SUCCESS
    {
        Ok(())
    } else {
        Err(failure(
            AgentErrorKind::SessionUnavailable,
            "cannot bound Accessibility messaging for the target application",
            true,
        ))
    }
}

fn set_bool_attribute(
    element: AxUiElementRef,
    attribute: &str,
    value: bool,
) -> Result<(), AgentError> {
    let value = unsafe {
        if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    };
    set_attribute(element, attribute, value)
}

fn set_attribute(
    element: AxUiElementRef,
    attribute: &str,
    value: CfTypeRef,
) -> Result<(), AgentError> {
    let attribute = create_string(attribute).ok_or_else(|| {
        failure(
            AgentErrorKind::Internal,
            "cannot encode the Accessibility attribute name",
            false,
        )
    })?;
    mutation_with_timeout(element, "AXUIElementSetAttributeValue", || unsafe {
        AXUIElementSetAttributeValue(element, attribute.0, value)
    })
}

fn action_names(element: AxUiElementRef) -> Vec<String> {
    let mut names = std::ptr::null();
    if unsafe { AXUIElementCopyActionNames(element, &mut names) } != AX_SUCCESS || names.is_null() {
        return Vec::new();
    }
    let names = OwnedCf(names);
    let count = unsafe { CFArrayGetCount(names.0) }.max(0);
    (0..count)
        .filter_map(|index| cf_string(unsafe { CFArrayGetValueAtIndex(names.0, index) }))
        .collect()
}

pub(super) fn create_string(value: &str) -> Option<OwnedCf> {
    let value = CString::new(value).ok()?;
    let string = unsafe {
        CFStringCreateWithCString(std::ptr::null(), value.as_ptr(), CF_STRING_ENCODING_UTF8)
    };
    (!string.is_null()).then_some(OwnedCf(string))
}

pub(super) fn cf_string(value: CfTypeRef) -> Option<String> {
    if value.is_null() || unsafe { CFGetTypeID(value) } != unsafe { CFStringGetTypeID() } {
        return None;
    }
    let length = unsafe { CFStringGetLength(value) };
    let capacity = unsafe { CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8) }
        .checked_add(1)?;
    let mut buffer = vec![0_u8; capacity as usize];
    if !unsafe {
        CFStringGetCString(
            value,
            buffer.as_mut_ptr().cast(),
            capacity,
            CF_STRING_ENCODING_UTF8,
        )
    } {
        return None;
    }
    CStr::from_bytes_until_nul(&buffer)
        .ok()
        .map(|value| value.to_string_lossy().into_owned())
}

pub(super) fn process_start(process_id: u32) -> Result<u64, AgentError> {
    libproc::pid_rusage::pidrusage::<libproc::pid_rusage::RUsageInfoV2>(process_id as i32)
        .map(|usage| usage.ri_proc_start_abstime)
        .map_err(|_| {
            failure(
                AgentErrorKind::SessionUnavailable,
                "cannot bind the foreground application to its process incarnation",
                true,
            )
        })
        .and_then(|started_at| {
            (started_at != 0).then_some(started_at).ok_or_else(|| {
                failure(
                    AgentErrorKind::SessionUnavailable,
                    "cannot bind the foreground application to its process incarnation",
                    true,
                )
            })
        })
}

pub(super) fn process_matches(pid: u32, started: u64) -> Option<bool> {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return (std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(false);
    }
    process_start(pid).ok().map(|actual| actual == started)
}

pub(super) fn window_closed(pid: u32, started: u64, fingerprint: &str) -> bool {
    IDENTITIES.with(|store| {
        store
            .borrow()
            .destroyed_window(fingerprint, pid, started, |id| {
                // Include hidden and minimized windows. Only a successful empty
                // lookup of the original CG window corroborates AX destruction.
                let list = OwnedCf(unsafe {
                    CGWindowListCopyWindowInfo(
                        core_graphics::window::kCGWindowListOptionIncludingWindow,
                        id as u32,
                    )
                });
                !list.0.is_null() && unsafe { CFArrayGetCount(list.0) } == 0
            })
    })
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

thread_local! { static IDENTITIES: RefCell<IdentityStore<OwnedCf>> = RefCell::new(IdentityStore::new(8192)); }

impl NativeElement for OwnedCf {
    fn same_element(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
    fn definitely_destroyed(&self) -> bool {
        let Some(attribute) = create_string("AXRole") else {
            return false;
        };
        let mut value = std::ptr::null();
        let status = unsafe { AXUIElementCopyAttributeValue(self.0, attribute.0, &mut value) };
        if !value.is_null() {
            drop(OwnedCf(value));
        }
        // kAXErrorInvalidUIElement; permission/timeout errors preserve identity.
        status == -25202
    }
}

fn failure(kind: AgentErrorKind, message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_ancestors_recognize_unnamed_popovers_and_lists_but_not_buttons() {
        assert_eq!(container_kind("AXPopover"), Some(AncestorKind::Boundary));
        assert_eq!(
            container_kind("AXWindow/AXDialog"),
            Some(AncestorKind::Boundary)
        );
        assert_eq!(container_kind("AXList"), Some(AncestorKind::Collection));
        assert_eq!(container_kind("AXButton"), None);
    }

    #[test]
    fn overview_folding_does_not_hide_incomplete_traversal() {
        let mut state = WalkState::default();
        assert_eq!(state.folded_count(Some(42)), 42);
        assert_eq!(state.folded_count(Some(0)), 0);
        state.depth_boundary(Some(0), true);
        assert!(state.charge_node(12, 12, false));
        assert!(!state.truncated);
        assert!(!state.charge_node(1, 12, false));
        assert!(state.truncated);
        assert_eq!(state.encoded_bytes, 12);
        assert_eq!(state.folded_count(Some(3)), 3);
        assert!(state.truncated);
        for count in [None, Some(usize::MAX)] {
            let mut state = WalkState::default();
            assert_eq!(state.folded_count(count), 0);
            assert!(state.truncated);
        }
        for count in [None, Some(1)] {
            let mut state = WalkState::default();
            state.depth_boundary(count, true);
            assert!(state.truncated);
        }
        let mut state = WalkState::default();
        assert!(state.charge_node(1, 12, true));
        assert!(state.truncated);
    }

    #[test]
    fn selection_reads_only_native_shapes_on_focused_unprotected_text() {
        use UiTextSelection::*;
        use core_foundation::base::CFRange;
        let make_range = |start, len| {
            let range = CFRange::init(start, len);
            let value = OwnedCf(unsafe {
                AXValueCreate(AX_VALUE_RANGE_TYPE, (&range as *const CFRange).cast())
            });
            assert!(!value.0.is_null());
            value
        };
        assert_eq!(text_range_shape(&make_range(4, 0)), Some(Caret));
        assert_eq!(text_range_shape(&make_range(4, 3)), Some(Range));
        assert_eq!(text_range_shape(&make_range(-1, 0)), None);
        assert_eq!(text_range_shape(&make_range(0, -1)), None);
        assert_eq!(text_range_shape(&create_string("invalid").unwrap()), None);
        let mut node = CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            native_id: None,
            parent_index: None,
            role: "AXTextField/AXSearchField".into(),
            name: None,
            value: None,
            is_protected: true,
            enabled: UiEnabledState::Enabled,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            supported_actions: vec![],
            ancestor_path: vec![],
            fingerprint: "input".into(),
        };
        observe_selection(&mut node, true, Some(true), || panic!(), || panic!());
        assert!(node.text_selection.is_none());
        node.is_protected = false;
        observe_selection(&mut node, false, Some(false), || Some(false), || panic!());
        assert_eq!((node.focused, node.selected), (None, None));
        observe_selection(&mut node, true, Some(false), || Some(false), || panic!());
        assert_eq!((node.focused, node.selected), (Some(false), Some(false)));
        observe_selection(
            &mut node,
            false,
            Some(true),
            || None,
            || Some(make_range(11, 2)),
        );
        assert_eq!(node.text_selection, Some(Range));
        assert_eq!(node.editable, None);
        let json = serde_json::to_value(&node).unwrap();
        assert_eq!(json["text_selection"], "range");
        assert!(json.get("editable").is_none());
        let mut item = CollectedUiNode {
            role: "AXRow".into(),
            text_selection: None,
            ..node
        };
        observe_selection(&mut item, false, Some(true), || Some(true), || panic!());
        assert_eq!(
            (item.focused, item.selected, item.text_selection),
            (Some(true), Some(true), None)
        );
    }

    #[test]
    fn enabled_evidence_and_explicit_invoke_names() {
        assert!(!semantic_protected("AXStaticText", "", false));
        assert!(semantic_protected("AXUnknown", "", false));
        assert!(semantic_protected("AXStaticText", "AXUnknown", false));
        assert!(semantic_protected("AXTextField", "", true));
        use UiEnabledState::*;
        assert_eq!(classify_enabled(AX_SUCCESS, Some(true)), Enabled);
        assert_eq!(classify_enabled(AX_SUCCESS, Some(false)), Disabled);
        assert_eq!(classify_enabled(-25205, None), Unsupported);
        for status in [AX_SUCCESS, -25212, -25204, AX_ERROR_INVALID_UI_ELEMENT] {
            assert_eq!(classify_enabled(status, None), Unknown);
        }
        for (names, expected) in [
            (vec![], None),
            (vec!["AXShowMenu"], None),
            (vec!["AXConfirm"], Some("AXConfirm")),
            (vec!["AXConfirm", "AXPress"], Some("AXPress")),
        ] {
            let names = names.into_iter().map(String::from).collect::<Vec<_>>();
            assert_eq!(invoke_name(&names), expected);
        }
    }
    #[test]
    #[ignore = "requires running Calendar and macOS Accessibility permission"]
    fn live_calendar_search_returns_window_relative_location() {
        let app = running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calendar"))
            .expect("Calendar must be running");
        let query = desk_agent_protocol::computer_use::UiInspectQuery {
            query: Some("AXScrollArea".into()),
            ..Default::default()
        };
        let tree = collect_application_selection(
            app.process_id,
            &app.image_path,
            None,
            12,
            100,
            65536,
            UiInspectScope::Content,
            None,
            Some(&query),
            false,
        )
        .unwrap();
        let nodes: Vec<_> = tree
            .nodes
            .iter()
            .filter(|n| n.location.bounds.is_some())
            .collect();
        assert!(!nodes.is_empty(), "expected located scroll areas");
        for node in nodes {
            let b = node.location.bounds.as_ref().unwrap();
            assert!(b.width > 0 && b.height > 0);
            assert!(node.window_fingerprint.is_some());
            eprintln!("{} {:?}", node.role, b);
        }
    }

    #[test]
    #[ignore = "requires running Calendar and macOS Accessibility permission"]
    fn live_calendar_window_sensitive_input_scan() {
        let app = running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calendar"))
            .expect("Calendar must already be running");
        super::super::native_ui_identity::run(move || {
            let root =
                OwnedCf(unsafe { AXUIElementCreateApplication(app.process_id as libc::pid_t) });
            let windows = copy_attribute(root.0, "AXWindows").expect("Calendar windows");
            let count = unsafe { CFArrayGetCount(windows.0) };
            assert!(count > 0);
            for index in 0..count {
                let window = OwnedCf(unsafe { CFRetain(CFArrayGetValueAtIndex(windows.0, index)) });
                let protected =
                    scan_protected_controls_raw(window, app.process_id, "selected_window")
                        .map_err(|failure| failure.error)?;
                assert!(
                    !protected,
                    "Calendar test window must not contain visible secure input"
                );
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn sensitive_input_visibility_tracks_hidden_and_clipped_content() {
        let rect = |x, y, w, h| CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h));
        let window = Some(rect(0.0, 0.0, 100.0, 100.0));
        let input = Some(rect(10.0, 10.0, 20.0, 10.0));
        assert!(protected_input_visible(false, input, window));
        assert!(!protected_input_visible(true, input, window));
        assert!(!protected_input_visible(
            false,
            Some(rect(100.0, 10.0, 20.0, 10.0)),
            window
        ));
        assert!(!protected_input_visible(
            false,
            Some(rect(10.0, 10.0, 0.0, 10.0)),
            window
        ));
        assert!(protected_input_visible(
            false,
            Some(rect(90.0, 10.0, 20.0, 10.0)),
            window
        ));
        let scroll = clip_protection_bounds(rect(0.0, 40.0, 100.0, 30.0), window);
        assert!(!protected_input_visible(false, input, Some(scroll)));
        // Unavailable visibility metadata is not proof that input is hidden.
        assert!(protected_input_visible(false, None, window));
    }

    #[test]
    fn ordinary_controls_do_not_require_optional_subrole_reads() {
        assert!(!role_can_contain_sensitive_value(Some("AXGroup")));
        assert!(!role_can_contain_sensitive_value(Some("AXButton")));
        assert!(role_can_contain_sensitive_value(Some("AXTextField")));
        assert!(role_can_contain_sensitive_value(None));
        let result =
            scan_protection_graph(0_u32, Instant::now() + Duration::from_secs(5), |id, _| {
                match id {
                    0 => Ok((false, vec![1, 2])),
                    2 => Ok((false, vec![])), // Hidden input does not stop sibling scanning.
                    _ => Ok((true, vec![])),
                }
            })
            .unwrap();
        assert!(result);
    }

    #[test]
    fn host_chrome_exception_does_not_hide_other_scan_failures() {
        assert!(ignore_host_chrome_children_error(
            true,
            "AXChildren",
            -25200,
            Some("AXMenuBar"),
            None,
        ));
        assert!(ignore_host_chrome_children_error(
            true,
            "AXChildren",
            -25200,
            Some("AXButton"),
            Some("AXFullScreenButton"),
        ));
        for (host, attribute, status, role, subrole) in [
            (false, "AXChildren", -25200, Some("AXMenuBar"), None),
            (true, "AXSubrole", -25200, Some("AXMenuBar"), None),
            (true, "AXChildren", -25204, Some("AXMenuBar"), None),
            (true, "AXChildren", -25200, Some("AXTextField"), None),
            (true, "AXChildren", -25200, Some("AXButton"), None),
            (
                true,
                "AXChildren",
                -25200,
                Some("AXButton"),
                Some("AXUnknown"),
            ),
            (
                false,
                "AXChildren",
                -25200,
                Some("AXButton"),
                Some("AXFullScreenButton"),
            ),
            (true, "AXChildren", -25200, None, None),
        ] {
            assert!(!ignore_host_chrome_children_error(
                host, attribute, status, role, subrole
            ));
        }
    }

    #[test]
    fn protection_scan_diagnostics_identify_the_failed_child() {
        let mut failed_position = None;
        let result = scan_protection_graph(
            0_u32,
            Instant::now() + Duration::from_secs(5),
            |id, position| {
                if *id == 2 {
                    failed_position = Some(position);
                    return Err(protection_scan_error(
                        "reading AXChildren failed (AX error -25200)",
                    )
                    .into());
                }
                Ok((false, vec![1, 2]))
            },
        );
        assert!(result.is_err());
        let position = failed_position.unwrap();
        assert_eq!(position.node_index, 1);
        assert_eq!(position.parent_index, Some(0));
        assert_eq!(position.depth, 1);
        assert_eq!(position.child_index, 1);
    }

    #[test]
    fn protection_scan_exceeds_projection_limits_and_handles_cycles() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut visits = 0;
        assert!(
            scan_protection_graph(0_u32, deadline, |id, _| {
                visits += 1;
                Ok((*id == 5000, vec![id + 1]))
            })
            .unwrap()
        );
        assert_eq!(visits, 5001);
        let mut visits = 0;
        assert!(
            !scan_protection_graph(0_u32, deadline, |id, _| {
                visits += 1;
                Ok((
                    false,
                    if *id == 0 {
                        (1..5001).collect()
                    } else {
                        vec![0]
                    },
                ))
            })
            .unwrap()
        );
        assert_eq!(visits, 5001);
    }

    #[test]
    fn protection_scan_reports_read_failure_and_timeout() {
        let error =
            scan_protection_graph(0_u32, Instant::now() + Duration::from_secs(5), |_, _| {
                Err(protection_scan_error("reading AXChildren failed").into())
            })
            .unwrap_err()
            .error;
        assert!(error.message.contains("could not complete"));
        assert!(error.retryable);
        assert!(scan_protection_graph(0_u32, Instant::now(), |_, _| Ok((false, vec![]))).is_err());
    }

    use super::*;

    #[test]
    fn native_mutation_errors_preserve_code_without_claiming_no_effect() {
        assert!(accessibility_mutation_status(0, "action").is_ok());
        for status in [-25202, -25204, -25206, -999] {
            let error = accessibility_mutation_status(status, "action").unwrap_err();
            assert!(error.message.contains(&status.to_string()));
            assert!(error.message.contains("may have taken effect"));
            assert!(!error.retryable);
        }
    }

    #[test]
    #[ignore = "requires background Calculator, Accessibility and Screen Recording permissions"]
    fn live_calculator_precise_read_and_independent_capture() {
        use desk_agent_protocol::computer_use::UiInspectQuery;
        let app = running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calculator"))
            .expect("running Calculator");
        assert_ne!(
            frontmost_application().unwrap().process_id,
            app.process_id,
            "Calculator must remain in background"
        );
        let all = collect_application(app.process_id, &app.image_path, 12, 300, 262144).unwrap();
        let query = UiInspectQuery {
            element_id: None,
            query: Some("AXStaticText".into()),
            ..Default::default()
        };
        let found = collect_application_selection(
            app.process_id,
            &app.image_path,
            None,
            12,
            300,
            262144,
            UiInspectScope::Content,
            None,
            Some(&query),
            false,
        )
        .unwrap();
        assert!(!found.truncated);
        assert!(!found.nodes.is_empty());
        assert!(found.nodes.iter().all(|node| node.role == "AXStaticText"));
        let display = found
            .nodes
            .iter()
            .find(|node| node.value.is_some())
            .unwrap();
        let single = collect_application_selection(
            app.process_id,
            &app.image_path,
            None,
            12,
            300,
            262144,
            UiInspectScope::Content,
            Some(&display.fingerprint),
            None,
            true,
        )
        .unwrap();
        assert_eq!(single.nodes.len(), 1);
        assert_eq!(single.nodes[0].value, display.value);
        assert_eq!(single.nodes[0].fingerprint, display.fingerprint);
        let identified = all
            .nodes
            .iter()
            .find(|node| node.native_id.is_some())
            .expect("a native identifier");
        let query = UiInspectQuery {
            element_id: None,
            query: identified.native_id.clone(),
            regex: false,
            ..Default::default()
        };
        let by_id = collect_application_selection(
            app.process_id,
            &app.image_path,
            None,
            12,
            300,
            262144,
            UiInspectScope::Content,
            None,
            Some(&query),
            false,
        )
        .unwrap();
        assert!(
            by_id
                .nodes
                .iter()
                .any(|node| node.fingerprint == identified.fingerprint)
        );
        let query = UiInspectQuery {
            element_id: None,
            query: Some("nonexistent-precise-query".into()),
            ..Default::default()
        };
        assert!(
            collect_application_selection(
                app.process_id,
                &app.image_path,
                None,
                12,
                300,
                262144,
                UiInspectScope::Content,
                None,
                Some(&query),
                false
            )
            .unwrap()
            .nodes
            .is_empty()
        );
        assert!(
            collect_application_selection(
                app.process_id,
                &app.image_path,
                None,
                12,
                300,
                262144,
                UiInspectScope::Content,
                Some("stale-fingerprint"),
                None,
                true
            )
            .is_err()
        );
        let window = all
            .nodes
            .iter()
            .find(|node| node.role.starts_with("AXWindow"))
            .unwrap();
        let target =
            resolve_window_capture_target(app.process_id, &app.image_path, &window.fingerprint)
                .unwrap();
        let settings = desk_signal_facade::model::desk_settings::DeskSettings {
            video_device_name: core_graphics::display::CGDisplay::main().id.to_string(),
            ..Default::default()
        };
        let shot = super::super::collectors::screen_capture::collect(
            &desk_agent_protocol::ScreenCaptureParams::default(),
            &settings,
            Some(target),
        )
        .unwrap();
        assert!(shot.width > 0 && shot.height > 0);
        assert_eq!(&shot.image[..4], &[0x89, b'P', b'N', b'G']);
        if let Ok(path) = std::env::var("LADM_WINDOW_CAPTURE_TEST_OUTPUT") {
            std::fs::write(path, &shot.image).unwrap();
        }
        assert_ne!(
            frontmost_application().unwrap().process_id,
            app.process_id,
            "capture must not activate Calculator"
        );
        println!(
            "Precise UI: all={}, text={}, element={}; background PNG={}x{}",
            all.nodes.len(),
            found.nodes.len(),
            single.nodes.len(),
            shot.width,
            shot.height
        );
    }

    #[test]
    fn menu_classification_does_not_hide_ordinary_controls() {
        for role in ["AXMenu", "AXMenuBar", "AXMenuItem", "AXMenuBarItem"] {
            assert!(is_menu_role(role));
        }
        for role in [
            "AXButton",
            "AXStaticText",
            "AXWindow",
            "AXGroup",
            "AXPopUpButton",
        ] {
            assert!(!is_menu_role(role));
        }
    }

    #[test]
    #[ignore = "requires a running Calculator and Accessibility permission"]
    fn live_calculator_content_and_menu_scopes_preserve_identity() {
        let calculator = running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calculator"))
            .expect("running Calculator");
        let read = |scope| {
            collect_application_with_scope(
                calculator.process_id,
                &calculator.image_path,
                12,
                1024,
                1024 * 1024,
                scope,
            )
            .unwrap()
        };
        let all = read(UiInspectScope::All);
        let content = read(UiInspectScope::Content);
        let menus = read(UiInspectScope::Menus);
        assert!(!all.truncated && !content.truncated && !menus.truncated);
        assert!(!content.nodes.is_empty() && !menus.nodes.is_empty());
        assert!(content.nodes.iter().all(|node| !is_menu_role(&node.role)));
        assert!(menus.nodes.iter().all(|node| is_menu_role(&node.role)));
        assert_eq!(all.nodes.len(), content.nodes.len() + menus.nodes.len());
        assert!(
            content
                .nodes
                .iter()
                .any(|node| node.role == "AXStaticText" && node.value.is_some())
        );
        for node in content.nodes.iter().chain(&menus.nodes) {
            let original =
                all.nodes
                    .iter()
                    .find(|original| original.fingerprint == node.fingerprint)
                    .unwrap_or_else(|| {
                        panic!(
                            "identity mismatch: {node:?}; same name: {:?}",
                            all.nodes
                                .iter()
                                .filter(|original| original.name == node.name
                                    && original.role == node.role)
                                .collect::<Vec<_>>()
                        )
                    });
            assert_eq!(original.name, node.name);
            assert_eq!(original.value, node.value);
        }
        let menu = menus
            .nodes
            .iter()
            .find(|node| {
                node.supported_actions
                    .contains(&UiSemanticActionKind::Invoke)
            })
            .expect("actionable menu");
        preflight_action(
            calculator.process_id,
            &calculator.image_path,
            &menu.fingerprint,
            &UiSemanticAction::Invoke,
        )
        .unwrap();
        let window = all
            .nodes
            .iter()
            .find(|node| node.role.starts_with("AXWindow"))
            .unwrap();
        let window_menus = collect_application_with_window_scope(
            calculator.process_id,
            &calculator.image_path,
            12,
            1024,
            1024 * 1024,
            UiInspectScope::Menus,
            Some(&window.fingerprint),
        )
        .unwrap();
        assert!(
            window_menus.nodes.is_empty(),
            "Calculator menu bar belongs to the application, not its window"
        );
        println!(
            "Calculator scopes: all={}, content={}, menus={}",
            all.nodes.len(),
            content.nodes.len(),
            menus.nodes.len()
        );
    }

    #[test]
    #[ignore = "requires a running background Calculator and Accessibility permission"]
    fn live_background_calculator_can_be_selected_without_activation() {
        let foreground = frontmost_application().unwrap();
        let calculator = running_applications()
            .unwrap()
            .into_iter()
            .find(|application| application.image_path.ends_with("/Calculator"))
            .expect("running Calculator");
        assert_ne!(
            foreground.process_id, calculator.process_id,
            "Calculator must be in the background"
        );
        let tree = collect_application(
            calculator.process_id,
            &calculator.image_path,
            16,
            1024,
            1024 * 1024,
        )
        .unwrap();
        assert!(!tree.nodes.is_empty());
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role.starts_with("AXWindow"))
        );
        assert_eq!(
            frontmost_application().unwrap().process_id,
            foreground.process_id
        );
        assert_eq!(
            application_by_pid(calculator.process_id)
                .unwrap()
                .process_started_at,
            calculator.process_started_at
        );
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
    fn toggle_state_rejects_mixed_or_unknown_numeric_values() {
        assert_eq!(toggle_state_from_number(0), Some(false));
        assert_eq!(toggle_state_from_number(1), Some(true));
        assert_eq!(toggle_state_from_number(2), None);
        assert_eq!(toggle_state_from_number(-1), None);
    }

    #[test]
    fn native_acceptance_does_not_claim_application_state_verification() {
        assert_eq!(AppliedUiAction::accepted().check, None);
    }

    #[test]
    #[ignore = "requires a macOS Aqua session with Accessibility permission"]
    fn live_session_probe_finds_the_frontmost_application() {
        let observed = observe_interactive_desktop().expect("interactive macOS session");
        let application = observed
            .foreground_application
            .expect("frontmost macOS application");
        assert!(application.process_id > 0);
        assert!(application.image_path.starts_with('/'));
    }

    #[test]
    #[ignore = "requires Calculator to be frontmost with Accessibility permission"]
    fn live_calculator_tree_and_invoke_use_the_production_ax_adapter() {
        let observed = observe_interactive_desktop().expect("interactive macOS session");
        let application = observed
            .foreground_application
            .expect("frontmost Calculator application");
        assert!(
            application.image_path.contains("/Calculator.app/"),
            "Calculator must be frontmost, got {}",
            application.image_path
        );
        let tree = collect_foreground(
            application.process_id,
            &application.image_path,
            8,
            512,
            256 * 1024,
        )
        .expect("bounded Calculator Accessibility tree");
        let button = tree
            .nodes
            .iter()
            .find(|node| {
                node.name.as_deref() == Some("1")
                    && node
                        .supported_actions
                        .contains(&UiSemanticActionKind::Invoke)
            })
            .expect("Calculator digit 1 button");
        preflight_action(
            application.process_id,
            &application.image_path,
            &button.fingerprint,
            &UiSemanticAction::Invoke,
        )
        .expect("Calculator invoke preflight");
        let result = apply_action(
            application.process_id,
            &application.image_path,
            &button.fingerprint,
            &UiSemanticAction::Invoke,
        )
        .expect("Calculator invoke");
        assert_eq!(result.check, None);
    }

    #[test]
    #[ignore = "requires Calculator to be frontmost, an Accessibility grant, and an external Calculator restart after the ready marker is written"]
    fn live_calculator_restart_rejects_the_stale_element_reference() {
        let observed = observe_interactive_desktop().expect("interactive macOS session");
        let application = observed
            .foreground_application
            .expect("frontmost Calculator application");
        assert!(
            application.image_path.contains("/Calculator.app/"),
            "Calculator must be frontmost, got {}",
            application.image_path
        );
        let tree = collect_foreground(
            application.process_id,
            &application.image_path,
            8,
            512,
            256 * 1024,
        )
        .expect("bounded Calculator Accessibility tree");
        let original_started_at =
            process_start(application.process_id).expect("Calculator process incarnation");
        let button = tree
            .nodes
            .iter()
            .find(|node| {
                node.name.as_deref() == Some("1")
                    && node
                        .supported_actions
                        .contains(&UiSemanticActionKind::Invoke)
            })
            .expect("Calculator digit 1 button");
        let stale_fingerprint = button.fingerprint.clone();

        let marker = std::env::var_os("LAD_AX_RESTART_READY_FILE")
            .expect("LAD_AX_RESTART_READY_FILE must name an external-harness marker");
        std::fs::write(&marker, application.process_id.to_string())
            .expect("write Calculator restart ready marker");

        let deadline = Instant::now() + Duration::from_secs(30);
        let (restarted_process_id, restarted_at) = 'restart: loop {
            assert!(
                Instant::now() < deadline,
                "Calculator was not restarted in time"
            );
            std::thread::sleep(Duration::from_millis(100));
            let process_ids = libproc::processes::pids_by_type(libproc::processes::ProcFilter::All)
                .expect("enumerate processes after Calculator restart");
            for process_id in process_ids {
                if process_id == 0 || process_id == application.process_id {
                    continue;
                }
                let Ok(image_path) = libproc::proc_pid::pidpath(process_id as i32) else {
                    continue;
                };
                if image_path == application.image_path
                    && let Ok(started_at) = process_start(process_id)
                {
                    break 'restart (process_id, started_at);
                }
            }
        };
        assert_ne!(restarted_at, original_started_at);

        let stale_for_lookup = stale_fingerprint.clone();
        assert!(
            super::super::native_ui_identity::run(move || Ok(retained_element(
                &stale_for_lookup,
                restarted_process_id,
                restarted_at
            )
            .is_err()))
            .unwrap(),
            "an old native element must not resolve in a restarted process"
        );

        let error = preflight_action(
            application.process_id,
            &application.image_path,
            &stale_fingerprint,
            &UiSemanticAction::Invoke,
        )
        .expect_err("an action bound to the old Calculator process must fail closed");
        assert_eq!(error.kind, AgentErrorKind::SessionUnavailable);
        let _ = std::fs::remove_file(marker);
    }
}

pub(super) fn retained_element_ids() -> Result<std::collections::HashSet<String>, AgentError> {
    super::native_ui_identity::run(|| Ok(IDENTITIES.with(|store| store.borrow().retained_ids())))
}

#[cfg(test)]
mod native_identity_tests {
    use super::*;
    #[test]
    fn repeated_native_application_handles_compare_as_one_identity() {
        super::super::native_ui_identity::run(|| {
            let pid = std::process::id();
            let first = OwnedCf(unsafe { AXUIElementCreateApplication(pid as i32) });
            let second = OwnedCf(unsafe { AXUIElementCreateApplication(pid as i32) });
            assert!(!first.0.is_null() && !second.0.is_null());
            assert!(first.same_element(&second));
            let first_key = unsafe { CFHash(first.0) }.to_le_bytes().to_vec();
            let second_key = unsafe { CFHash(second.0) }.to_le_bytes().to_vec();
            let mut registry = IdentityStore::new(4);
            let id = registry.identify(pid, 1, first_key, first)?;
            assert_eq!(registry.identify(pid, 1, second_key, second)?, id);
            Ok(())
        })
        .unwrap();
    }
}

fn retained_element(id: &str, process_id: u32, started: u64) -> Result<OwnedCf, AgentError> {
    IDENTITIES.with(|store| store.borrow_mut().get(id, process_id, started))
        .ok_or_else(|| failure(AgentErrorKind::InvalidInput, "the native UI element was destroyed or belongs to a different process lifetime; search for a new element", false))
}

#[cfg(test)]
mod native_value_tests {
    use super::*;

    #[test]
    fn readback_compares_full_utf16_and_exact_native_types() {
        use core_foundation::{base::TCFType, string::CFString};
        for (expected, actual, equal) in [
            ("", "", true),
            (" 中文😀 ", " 中文😀 ", true),
            ("é", "e\u{301}", false),
            ("a\0b", "a\0c", false),
            ("42", "42 ", false),
            ("text", "text\n", false),
        ] {
            let a = CFString::new(expected);
            let b = CFString::new(actual);
            assert_eq!(
                native_value_matches(a.as_CFTypeRef(), b.as_CFTypeRef()),
                Some(equal)
            );
        }
        let at = OwnedCf(unsafe { CFDateCreate(std::ptr::null(), 810_000_000.0) });
        let same = OwnedCf(unsafe { CFDateCreate(std::ptr::null(), 810_000_000.0) });
        let later = OwnedCf(unsafe { CFDateCreate(std::ptr::null(), 810_000_000.001) });
        assert_eq!(native_value_matches(at.0, same.0), Some(true));
        assert_eq!(native_value_matches(at.0, later.0), Some(false));
        assert_eq!(
            native_value_matches(at.0, create_string("810000000").unwrap().0),
            None
        );
    }

    #[test]
    fn dates_are_readable_and_written_as_dates() {
        let native = OwnedCf(unsafe { CFDateCreate(std::ptr::null(), 810_000_000.0) });
        let before = native_date(native.0).unwrap();
        assert!(native_value_text(native.0).unwrap().contains('T'));
        let changed = encode_native_value(native.0, "2026-09-11").unwrap();
        assert_eq!(unsafe { CFGetTypeID(changed.0) }, unsafe {
            CFDateGetTypeID()
        });
        let after = native_date(changed.0).unwrap();
        assert_eq!(after.date().to_string(), "2026-09-11");
        assert_eq!(after.time(), before.time());
        let time = encode_native_value(changed.0, "09:00").unwrap();
        assert_eq!(
            native_date(time.0)
                .unwrap()
                .strftime("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-09-11 09:00"
        );
        assert!(encode_native_value(native.0, "9/11/2026").is_err());
    }

    #[test]
    fn numeric_and_string_values_keep_their_native_types() {
        let text = create_string("old").unwrap();
        assert_eq!(
            native_value_text(encode_native_value(text.0, "new").unwrap().0).as_deref(),
            Some("new")
        );
        let number = 12.5_f64;
        let native = OwnedCf(unsafe {
            CFNumberCreate(
                std::ptr::null(),
                CF_NUMBER_DOUBLE_TYPE,
                std::ptr::addr_of!(number).cast(),
            )
        });
        let changed = encode_native_value(native.0, "42.25").unwrap();
        assert_eq!(native_value_matches(changed.0, changed.0), Some(true));
        assert_eq!(native_value_matches(native.0, changed.0), Some(false));
        assert_eq!(native_value_text(changed.0).as_deref(), Some("42.25"));
        assert!(encode_native_value(native.0, "NaN").is_err());
        assert!(!native_value_supported(unsafe { kCFBooleanTrue }));
    }
}

/// Resolve the exact native window and optional control without activating the application.
#[cfg(test)]
pub(super) fn background_target(
    pid: u32,
    image_path: String,
    window_fingerprint: String,
    element_fingerprint: Option<String>,
    keyboard: bool,
) -> Result<super::macos_background_input::Target, AgentError> {
    let started_at = process_start(pid)?;
    background_target_with_windows(
        pid,
        image_path,
        started_at,
        window_fingerprint,
        element_fingerprint,
        keyboard,
        None,
    )
}

/// Resolve the exact native window and optional control, optionally reusing a
/// snapshot of CG windows across steps in a batch.
pub(super) fn background_target_with_windows(
    pid: u32,
    image_path: String,
    expected_process_started_at: u64,
    window_fingerprint: String,
    element_fingerprint: Option<String>,
    keyboard: bool,
    cached_windows: Option<&[OnscreenWindowInfo]>,
) -> Result<super::macos_background_input::Target, AgentError> {
    let cached_windows = cached_windows.map(|w| w.to_vec());
    super::native_ui_identity::run(move || {
        if process_start(pid)? != expected_process_started_at {
            return Err(failure(
                AgentErrorKind::PermissionDenied,
                "approved application process has restarted or is unavailable",
                false,
            ));
        }
        let window = locate_action_target(pid, &image_path, None, &window_fingerprint)?;
        let bad = || {
            failure(
                AgentErrorKind::SessionUnavailable,
                "Background input window is unavailable; read the application's windows again",
                false,
            )
        };
        if attribute_string(window.0, "AXRole").as_deref() != Some("AXWindow")
            || attribute_bool(window.0, "AXMinimized").unwrap_or(false)
        {
            return Err(bad());
        }
        let app = OwnedCf(unsafe { AXUIElementCreateApplication(pid as i32) });
        if keyboard {
            let focused = copy_attribute(app.0, "AXFocusedWindow").ok_or_else(bad)?;
            if !focused.same_element(&window) {
                return Err(failure(
                    AgentErrorKind::SessionUnavailable,
                    "The requested window is not this application's keyboard input window; inspect its windows before typing. No input was dispatched",
                    false,
                ));
            }
        }
        let origin = attribute_point(window.0, "AXPosition").ok_or_else(bad)?;
        let size = attribute_size(window.0, "AXSize").ok_or_else(bad)?;
        if ![origin.x, origin.y, size.width, size.height]
            .iter()
            .all(|v| v.is_finite())
            || size.width <= 0.0
            || size.height <= 0.0
        {
            return Err(bad());
        }
        // Keyboard delivery needs only the application's input window, not
        // screen-recording access or a CoreGraphics window number.
        if keyboard {
            return Ok(super::macos_background_input::Target {
                pid,
                window_id: 0,
                origin,
                width: size.width,
                height: size.height,
                element_point: None,
            });
        }
        let point = if let Some(fingerprint) = element_fingerprint {
            let element = locate_action_target(pid, &image_path, None, &fingerprint)?;
            let owner = copy_attribute(element.0, "AXWindow").ok_or_else(bad)?;
            if !owner.same_element(&window) {
                return Err(failure(
                    AgentErrorKind::InvalidInput,
                    "Mouse element belongs to another window; no input was dispatched",
                    false,
                ));
            }
            let p = attribute_point(element.0, "AXPosition").ok_or_else(bad)?;
            let s = attribute_size(element.0, "AXSize").ok_or_else(bad)?;
            let mut left = p.x.max(origin.x);
            let mut top = p.y.max(origin.y);
            let mut right = (p.x + s.width).min(origin.x + size.width);
            let mut bottom = (p.y + s.height).min(origin.y + size.height);
            let mut parent = copy_attribute(element.0, "AXParent");
            for _ in 0..32 {
                let Some(current) = parent else { break };
                if current.same_element(&window) {
                    break;
                }
                if attribute_string(current.0, "AXRole").as_deref() == Some("AXScrollArea")
                    && let (Some(p), Some(s)) = (
                        attribute_point(current.0, "AXPosition"),
                        attribute_size(current.0, "AXSize"),
                    )
                {
                    left = left.max(p.x);
                    top = top.max(p.y);
                    right = right.min(p.x + s.width);
                    bottom = bottom.min(p.y + s.height);
                }
                parent = copy_attribute(current.0, "AXParent");
            }
            if left >= right || top >= bottom {
                return Err(failure(
                    AgentErrorKind::InvalidInput,
                    "Mouse element is outside the visible window; read or scroll before clicking",
                    false,
                ));
            }
            Some(CGPoint::new((left + right) / 2.0, (top + bottom) / 2.0))
        } else {
            None
        };
        let title = attribute_string(window.0, "AXTitle").unwrap_or_default();
        let windows = match cached_windows {
            Some(list) => list,
            None => onscreen_window_list().map_err(|_| bad())?,
        };
        let candidates: Vec<u32> = windows
            .iter()
            .filter(|w| {
                w.owner_pid == pid
                    && w.layer == 0
                    && [
                        w.bounds.origin.x - origin.x,
                        w.bounds.origin.y - origin.y,
                        w.bounds.size.width - size.width,
                        w.bounds.size.height - size.height,
                    ]
                    .iter()
                    .all(|d| d.abs() < 1.0)
                    // Window names may be redacted without capture permission. PID,
                    // layer and current geometry must still identify exactly one window.
                    && w.window_title
                        .as_ref()
                        .is_none_or(|name| name.is_empty() || name == &title)
            })
            .map(|w| w.window_id)
            .collect();
        if candidates.len() != 1 {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "Cannot uniquely map the observed window to its native window ID; no input was dispatched",
                false,
            ));
        }
        Ok(super::macos_background_input::Target {
            pid,
            window_id: candidates[0],
            origin,
            width: size.width,
            height: size.height,
            element_point: point,
        })
    })
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    pub(super) fn CGRectMakeWithDictionaryRepresentation(
        dictionary: CfTypeRef,
        rect: *mut CGRect,
    ) -> bool;
    pub(super) fn CGWindowListCopyWindowInfo(options: u32, relative: u32) -> CfTypeRef;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(super) fn CFDictionaryGetValue(dictionary: CfTypeRef, key: CfTypeRef) -> CfTypeRef;
}

#[cfg(test)]
#[path = "macos_background_input_live_tests.rs"]
mod background_input_live_tests;

#[cfg(test)]
mod location_tests {
    use super::*;
    #[test]
    fn window_relative_bounds_clip_sidebar_and_ignore_desktop_origin() {
        let window = CGRect::new(&CGPoint::new(-800.0, 25.0), &CGSize::new(1000.0, 600.0));
        let sidebar = CGRect::new(&CGPoint::new(-800.0, 85.0), &CGSize::new(180.0, 360.0));
        let b = pixel_visible_bounds(sidebar, window).unwrap();
        assert_eq!((b.x, b.y, b.width, b.height), (0, 60, 180, 360));
        let outside = CGRect::new(&CGPoint::new(300.0, 25.0), &CGSize::new(20.0, 20.0));
        assert!(
            pixel_visible_bounds(clip_protection_bounds(outside, Some(window)), window).is_none()
        );
        let partial = CGRect::new(&CGPoint::new(-850.0, 25.0), &CGSize::new(100.0, 60.0));
        let b =
            pixel_visible_bounds(clip_protection_bounds(partial, Some(window)), window).unwrap();
        assert_eq!((b.x, b.y, b.width, b.height), (0, 0, 50, 60));
    }
    #[test]
    fn invalid_geometry_does_not_fabricate_coordinates() {
        let zero = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 0.0));
        assert!(pixel_visible_bounds(zero, zero).is_none());
        let invalid = CGRect::new(&CGPoint::new(f64::NAN, 0.0), &CGSize::new(100.0, 100.0));
        assert!(pixel_visible_bounds(invalid, invalid).is_none());
    }
}

#[cfg(test)]
mod dialog_discovery_and_credential_guard_tests {
    use super::*;

    #[test]
    fn onscreen_window_filter_keeps_dialog_layers_and_excludes_chrome_and_tiny_sentinels() {
        assert!(include_onscreen_window(0, 1.0, 800.0, 600.0));
        assert!(include_onscreen_window(3, 1.0, 320.0, 200.0));
        assert!(include_onscreen_window(26, 0.5, 260.0, 212.0));
        assert!(include_onscreen_window(999, 1.0, 16.0, 16.0));
        assert!(!include_onscreen_window(-1, 1.0, 800.0, 600.0));
        assert!(!include_onscreen_window(20, 1.0, 800.0, 60.0));
        assert!(!include_onscreen_window(24, 1.0, 1440.0, 24.0));
        assert!(!include_onscreen_window(25, 1.0, 120.0, 24.0));
        assert!(!include_onscreen_window(1000, 1.0, 800.0, 600.0));
        assert!(!include_onscreen_window(0, 0.0, 800.0, 600.0));
        assert!(!include_onscreen_window(0, f64::NAN, 800.0, 600.0));
        assert!(!include_onscreen_window(0, 1.0, 15.9, 100.0));
        assert!(!include_onscreen_window(0, 1.0, 100.0, 15.0));
    }

    #[test]
    fn running_application_filter_applies_credential_blocklist_before_regular_retention() {
        assert!(!should_include_running_application(
            0,
            "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow",
            true
        ));
        assert!(!should_include_running_application(
            0,
            "/Applications/1Password.app/Contents/MacOS/1Password",
            true
        ));
        assert!(!should_include_running_application(
            0,
            "/System/Library/Frameworks/SecurityInterface.framework/Versions/A/XPCServices/SecurityAgent.xpc/Contents/MacOS/SecurityAgent",
            true
        ));
        assert!(!should_include_running_application(
            1,
            "/System/Library/CoreServices/UserNotificationCenter.app/Contents/MacOS/UserNotificationCenter",
            false
        ));
        assert!(should_include_running_application(
            1,
            "/System/Library/CoreServices/UserNotificationCenter.app/Contents/MacOS/UserNotificationCenter",
            true
        ));
        assert!(should_include_running_application(
            0,
            "/System/Applications/Calculator.app/Contents/MacOS/Calculator",
            false
        ));
    }

    #[test]
    fn credential_window_record_blocks_high_layer_cross_uid_and_fails_closed_on_missing_fields() {
        let rect = Some(CGRect::new(
            &CGPoint::new(0.0, 0.0),
            &CGSize::new(300.0, 200.0),
        ));
        // Layer >= 1000 ScreenSaverEngine / SecurityAgent with fractional alpha must STILL block.
        assert!(
            evaluate_credential_window_record(
                Some(2000),
                Some(0.5),
                rect,
                Some(88),
                Some("ScreenSaverEngine"),
                |_| None,
            )
            .unwrap()
        );
        // Cross-UID owner_name catches SecurityAgent/coreautha even when pidpath fails.
        assert!(
            evaluate_credential_window_record(
                Some(26),
                Some(1.0),
                rect,
                Some(92),
                Some("SecurityAgent"),
                |_| None,
            )
            .unwrap()
        );
        assert!(
            evaluate_credential_window_record(
                Some(10),
                Some(1.0),
                rect,
                Some(93),
                Some("coreautha"),
                |_| None,
            )
            .unwrap()
        );
        // Executable basename catches renamed/localized owner names.
        assert!(
            evaluate_credential_window_record(
                Some(0),
                Some(1.0),
                rect,
                Some(100),
                Some("Password Prompt"),
                |_| Some("/Applications/Bitwarden.app/Contents/MacOS/Bitwarden".into()),
            )
            .unwrap()
        );
        // Benign WindowServer window with owner_name passes cleanly.
        assert!(
            !evaluate_credential_window_record(
                Some(24),
                Some(1.0),
                rect,
                Some(150),
                Some("Window Server"),
                |_| None,
            )
            .unwrap()
        );
        // Missing fields or unreadable owner without owner_name or pidpath fail closed.
        assert!(
            evaluate_credential_window_record(Some(0), None, rect, Some(10), Some("App"), |_| None)
                .is_err()
        );
        assert!(
            evaluate_credential_window_record(
                Some(0),
                Some(1.0),
                None,
                Some(10),
                Some("App"),
                |_| None
            )
            .is_err()
        );
        assert!(
            evaluate_credential_window_record(Some(0), Some(1.0), rect, None, Some("App"), |_| {
                None
            })
            .is_err()
        );
        assert!(
            evaluate_credential_window_record(Some(0), Some(1.0), rect, Some(10), None, |_| None)
                .is_err()
        );
    }

    #[test]
    fn truncate_utf8_bytes_respects_char_boundaries_and_whitespace() {
        assert_eq!(truncate_utf8_bytes("   ", 64), None);
        let long = "提示：".repeat(20); // 180 bytes
        let cut = truncate_utf8_bytes(&long, MAX_WINDOW_TITLE_BYTES).unwrap();
        assert!(cut.len() <= MAX_WINDOW_TITLE_BYTES);
        assert!(cut.is_char_boundary(cut.len()));
    }

    #[test]
    fn invalid_ax_element_maps_to_retryable_scan_failure_without_panic() {
        // Null AXUIElementRef triggers kAXErrorInvalidUIElement (-25202) or failure.
        let result = protection_attribute_raw(std::ptr::null(), "AXSubrole", false);
        assert!(result.is_err());
    }

    #[test]
    fn decode_ax_point_and_size_reject_non_ax_value_cf_types() {
        assert!(decode_ax_point(std::ptr::null()).is_none());
        assert!(decode_ax_size(std::ptr::null()).is_none());
        let boolean = unsafe { kCFBooleanTrue };
        assert!(decode_ax_point(boolean).is_none());
        assert!(decode_ax_size(boolean).is_none());
        let point = CGPoint::new(12.5, 34.5);
        let size = CGSize::new(100.0, 200.0);
        let point_val = OwnedCf(unsafe {
            AXValueCreate(AX_VALUE_CGPOINT_TYPE, (&point as *const CGPoint).cast())
        });
        let size_val = OwnedCf(unsafe {
            AXValueCreate(AX_VALUE_CGSIZE_TYPE, (&size as *const CGSize).cast())
        });
        let decoded_point = decode_ax_point(point_val.0).unwrap();
        assert_eq!((decoded_point.x, decoded_point.y), (12.5, 34.5));
        let decoded_size = decode_ax_size(size_val.0).unwrap();
        assert_eq!((decoded_size.width, decoded_size.height), (100.0, 200.0));
        assert!(decode_ax_point(size_val.0).is_none());
        assert!(decode_ax_size(point_val.0).is_none());
    }
}
