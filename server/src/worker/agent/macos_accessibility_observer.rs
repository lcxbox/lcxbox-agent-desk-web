//! Bounded macOS Accessibility observation for the active Aqua session.

use desk_agent_protocol::computer_use::UiInspectScope;
use std::ffi::{CStr, CString, c_char, c_void};
use std::time::{Duration, Instant};

use super::native_ui_identity::{IdentityStore, NativeElement};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use desk_agent_protocol::computer_use::{UiSemanticAction, UiSemanticActionKind};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use objc2::rc::autoreleasepool;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use std::cell::RefCell;

use super::computer_use_broker::{
    CollectedUiNode, CollectedUiTree, ObservedApplication, ObservedDesktop,
};

type CfTypeRef = *const c_void;
type CfStringRef = *const c_void;
type CfArrayRef = *const c_void;
type CfTypeId = usize;
type AxUiElementRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const AX_SUCCESS: i32 = 0;
const HARD_DEADLINE: Duration = Duration::from_secs(2);
const AX_MESSAGE_TIMEOUT_SECONDS: f32 = 0.1;
// Traversal uses short per-node reads; actions may open a popover or run an
// application handler. Reusing the traversal timeout can report an unknown
// outcome after a successful click. Never retry a mutation on timeout.
const AX_ACTION_TIMEOUT_SECONDS: f32 = 3.0;
const MAX_STRING_BYTES: usize = 16 * 1024;
const OBJECT_REF_BUDGET: usize = 320;
const CF_NUMBER_SINT64_TYPE: i32 = 4;
const AX_VALUE_CGPOINT_TYPE: i32 = 1;
const AX_VALUE_CGSIZE_TYPE: i32 = 2;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: libc::pid_t) -> AxUiElementRef;
    fn AXUIElementCopyAttributeValue(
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
    fn AXValueGetType(value: CfTypeRef) -> i32;
    fn AXValueGetValue(value: CfTypeRef, value_type: i32, value_ptr: *mut c_void) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetTypeID() -> CfTypeId;
    fn CFRelease(value: CfTypeRef);
    fn CFEqual(a: CfTypeRef, b: CfTypeRef) -> u8;
    fn CFHash(value: CfTypeRef) -> usize;
    fn CFRetain(value: CfTypeRef) -> CfTypeRef;
    fn CFGetTypeID(value: CfTypeRef) -> CfTypeId;
    fn CFStringGetTypeID() -> CfTypeId;
    fn CFDateGetTypeID() -> CfTypeId;
    fn CFDateGetAbsoluteTime(value: CfTypeRef) -> f64;
    fn CFDateCreate(allocator: CfTypeRef, at: f64) -> CfTypeRef;
    fn CFNumberCreate(allocator: CfTypeRef, number_type: i32, value: *const c_void) -> CfTypeRef;
    fn CFBooleanGetTypeID() -> CfTypeId;
    fn CFBooleanGetValue(value: CfTypeRef) -> bool;
    fn CFNumberGetTypeID() -> CfTypeId;
    fn CFNumberGetValue(number: CfTypeRef, number_type: i32, value: *mut c_void) -> bool;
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
    fn CFArrayGetCount(array: CfArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfArrayRef, index: isize) -> CfTypeRef;
}

struct OwnedCf(CfTypeRef);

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
    found_menu_window: bool,
    visited: usize,
    read_bytes: usize,
    encoded_bytes: usize,
    truncated: bool,
}

struct WalkConfig {
    query: Option<desk_agent_protocol::computer_use::UiInspectQuery>,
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

pub(super) struct AppliedUiAction {
    pub(super) changed: bool,
    pub(super) verified: bool,
    pub(super) summary: String,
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
        max_depth,
        max_nodes,
        max_bytes,
        scope,
        menu_window,
        None,
        false,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
pub(super) fn collect_application_selection(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
    menu_window: Option<&str>,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    element_only: bool,
) -> Result<CollectedUiTree, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let query = query.cloned();
    let selection = menu_window.map(str::to_owned);
    super::native_ui_identity::run(move || {
        collect_application_selection_inner(
            expected_process_id,
            &expected_image_path,
            max_depth,
            max_nodes,
            max_bytes,
            scope,
            selection.as_deref(),
            query.as_ref(),
            element_only,
        )
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
fn collect_application_selection_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    max_depth: u16,
    max_nodes: u32,
    max_bytes: u32,
    scope: UiInspectScope,
    menu_window: Option<&str>,
    query: Option<&desk_agent_protocol::computer_use::UiInspectQuery>,
    element_only: bool,
) -> Result<CollectedUiTree, AgentError> {
    if !crate::macos_permissions::probe().accessibility {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "macOS Accessibility permission is required for semantic UI inspection",
            false,
        ));
    }
    let current = application_by_pid(expected_process_id)?;
    if current.process_id != expected_process_id || current.image_path != expected_image_path {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application changed during Accessibility inspection",
            true,
        ));
    }
    let root = unsafe { AXUIElementCreateApplication(expected_process_id as libc::pid_t) };
    if root.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application has no Accessibility root",
            true,
        ));
    }
    let root = OwnedCf(root);
    let root = if let Some(id) = menu_window {
        retained_element(id, expected_process_id, process_start(expected_process_id)?)?
    } else {
        root
    };
    set_messaging_timeout(root.0)?;
    let config = WalkConfig {
        query: query.cloned(),
        element_only,
        menu_window: menu_window.map(str::to_owned),
        scope,
        process_id: expected_process_id,
        process_started_at: process_start(expected_process_id)?,
        max_depth,
        max_nodes: max_nodes as usize,
        max_bytes: max_bytes as usize,
        deadline: super::native_ui_identity::sample_deadline()
            .unwrap_or_else(|| Instant::now() + HARD_DEADLINE),
    };
    let mut state = WalkState::default();
    let mut nodes = Vec::new();
    walk(
        root.0, None, 0, 0, false, false, &config, &mut state, &mut nodes,
    )?;
    if menu_window.is_some()
        && !state.found_menu_window
        && !(state.truncated && super::native_ui_identity::sample_deadline().is_some())
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected UI root was not found within the bounded search",
            true,
        ));
    }
    if application_by_pid(expected_process_id)?.process_started_at != current.process_started_at {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected application restarted during inspection",
            true,
        ));
    }
    Ok(CollectedUiTree {
        nodes,
        visited: state.visited as u32,
        read_bytes: state.read_bytes as u32,
        truncated: state.truncated,
    })
}

pub(super) fn foreground_contains_protected_control(
    expected_process_id: u32,
    expected_image_path: &str,
) -> Result<bool, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    super::native_ui_identity::run(move || {
        let before = frontmost_application()?;
        if before.process_id != expected_process_id || before.image_path != expected_image_path {
            return Err(protection_scan_error("foreground application changed"));
        }
        let root = unsafe { AXUIElementCreateApplication(expected_process_id as libc::pid_t) };
        if root.is_null() {
            return Err(protection_scan_error(
                "application has no Accessibility root",
            ));
        }
        let protected =
            scan_protected_controls(OwnedCf(root), expected_process_id, "foreground_application")?;
        let after = frontmost_application()?;
        if after.process_id != before.process_id
            || after.image_path != before.image_path
            || after.process_started_at != before.process_started_at
        {
            return Err(protection_scan_error(
                "foreground application changed during scan",
            ));
        }
        Ok(protected)
    })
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
    mut inspect: impl FnMut(&T, ProtectionScanPosition) -> Result<(bool, Vec<T>), AgentError>,
) -> Result<bool, AgentError> {
    let mut pending = vec![(root, None, 0, 0)];
    let mut visited = std::collections::HashSet::new();
    while let Some((element, parent_index, depth, child_index)) = pending.pop() {
        if Instant::now() >= deadline {
            return Err(protection_scan_error("Accessibility traversal timed out"));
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
            return Err(protection_scan_error("Accessibility traversal timed out"));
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

fn protection_attribute(
    element: AxUiElementRef,
    name: &str,
    is_host_application: bool,
) -> Result<Option<OwnedCf>, AgentError> {
    let attribute = create_string(name)
        .ok_or_else(|| protection_scan_error("could not allocate Accessibility attribute"))?;
    let mut value = std::ptr::null();
    let started = Instant::now();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &mut value) };
    let elapsed = started.elapsed();
    let value = (!value.is_null()).then_some(OwnedCf(value));
    match status {
        AX_SUCCESS if value.is_some() => Ok(value),
        // Optional attributes: kAXErrorAttributeUnsupported / kAXErrorNoValue.
        -25205 | -25212 => Ok(None),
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
            Err(protection_scan_error(&format!(
                "reading {name} failed (AX error {status})"
            )))
        }
    }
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

fn scan_protected_controls(
    root: OwnedCf,
    process_id: u32,
    scope: &str,
) -> Result<bool, AgentError> {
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
    let result = scan_protection_graph(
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
                let subrole = protection_attribute(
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
            let Some(children) =
                protection_attribute(element.0.0, "AXChildren", process_id == std::process::id())?
            else {
                return Ok((false, Vec::new()));
            };
            if unsafe { CFGetTypeID(children.0) != CFArrayGetTypeID() } {
                return Err(protection_scan_error("invalid Accessibility children"));
            }
            let count = unsafe { CFArrayGetCount(children.0) }.max(0);
            let mut pending = Vec::new();
            for index in 0..count {
                let child = unsafe { CFArrayGetValueAtIndex(children.0, index) };
                if child.is_null() {
                    return Err(protection_scan_error("invalid Accessibility child"));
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
    let element =
        locate_action_target(expected_process_id, expected_image_path, target_fingerprint)?;
    validate_action_target(element.0, action)
}

pub(super) fn resolve_window_capture_target(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
) -> Result<super::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    super::native_ui_identity::run(move || {
        resolve_window_capture_target_inner(
            expected_process_id,
            &expected_image_path,
            &target_fingerprint,
        )
    })
}

fn resolve_window_capture_target_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
) -> Result<super::collectors::screen_capture::WindowCaptureTarget, AgentError> {
    let element =
        locate_action_target(expected_process_id, expected_image_path, target_fingerprint)?;
    let role = attribute_string(element.0, "AXRole").unwrap_or_default();
    if role != "AXWindow" {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "the owner-selected Accessibility reference is no longer a window",
            false,
        ));
    }
    if attribute_bool(element.0, "AXMinimized").unwrap_or(false) {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the selected window is minimized; restore it before requesting a fresh screenshot",
            true,
        ));
    }
    if scan_protected_controls(
        OwnedCf(unsafe { CFRetain(element.0) }),
        expected_process_id,
        "selected_window",
    )? {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "the selected window contains a protected UI control",
            false,
        ));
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
        ));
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

impl AppliedUiAction {
    // Verification covers native API completion, not the user's intended UI state.
    fn accepted(changed: bool) -> Self {
        Self {
            changed,
            verified: true,
            summary: "Native UI API completed successfully; application state is not verified. Use inspect_desktop_ui to check the expected result before deciding the next action.".into(),
        }
    }
}

pub(super) fn apply_action(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<AppliedUiAction, AgentError> {
    let expected_image_path = expected_image_path.to_owned();
    let target_fingerprint = target_fingerprint.to_owned();
    let action = action.clone();
    super::native_ui_identity::run(move || {
        apply_action_inner(
            expected_process_id,
            &expected_image_path,
            &target_fingerprint,
            &action,
        )
    })
}

fn apply_action_inner(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<AppliedUiAction, AgentError> {
    let element =
        locate_action_target(expected_process_id, expected_image_path, target_fingerprint)?;
    validate_action_target(element.0, action)?;
    match action {
        UiSemanticAction::Invoke => {
            let names = action_names(element.0);
            let name = if names.iter().any(|name| name == "AXPress") {
                "AXPress"
            } else {
                "AXConfirm"
            };
            super::native_ui_identity::check_mutation()?;
            perform_action(element.0, name)?;
            Ok(AppliedUiAction::accepted(true))
        }
        UiSemanticAction::Select => {
            super::native_ui_identity::check_mutation()?;
            set_bool_attribute(element.0, "AXSelected", true)?;
            Ok(AppliedUiAction::accepted(true))
        }
        UiSemanticAction::Toggle { desired } => {
            let before = attribute_toggle_state(element.0).ok_or_else(|| {
                failure(
                    AgentErrorKind::UnsupportedCapability,
                    "the Accessibility target has no boolean toggle state",
                    false,
                )
            })?;
            if before != *desired {
                super::native_ui_identity::check_mutation()?;
                perform_action(element.0, "AXPress")?;
            }
            Ok(AppliedUiAction::accepted(before != *desired))
        }
        UiSemanticAction::Focus => {
            super::native_ui_identity::check_mutation()?;
            set_bool_attribute(element.0, "AXFocused", true)?;
            Ok(AppliedUiAction::accepted(true))
        }
        UiSemanticAction::SetValue { value } => {
            if value.len() > MAX_STRING_BYTES {
                return Err(failure(
                    AgentErrorKind::OutputLimitExceeded,
                    "the Accessibility value exceeds its bounded action ceiling",
                    false,
                ));
            }
            let current = copy_attribute(element.0, "AXValue").ok_or_else(|| {
                failure(AgentErrorKind::InvalidInput,
                    "Cannot read the native AXValue type; inspect the current UI before choosing another action. No write was attempted.", false)
            })?;
            let value_ref = encode_native_value(current.0, value)?;
            super::native_ui_identity::check_mutation()?;
            set_attribute(element.0, "AXValue", value_ref.0)?;
            Ok(AppliedUiAction::accepted(true))
        }
        UiSemanticAction::Scroll { .. } => Err(failure(
            AgentErrorKind::UnsupportedCapability,
            "this Accessibility semantic action is not enabled by the macOS adapter",
            false,
        )),
    }
}

fn locate_action_target(
    expected_process_id: u32,
    expected_image_path: &str,
    target_fingerprint: &str,
) -> Result<OwnedCf, AgentError> {
    if !crate::macos_permissions::probe().accessibility {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "macOS Accessibility permission is required for semantic UI actions",
            false,
        ));
    }
    let current = application_by_pid(expected_process_id)?;
    if current.process_id != expected_process_id || current.image_path != expected_image_path {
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
    set_messaging_timeout(element.0)?;
    Ok(element)
}

fn control_roles(element: AxUiElementRef) -> (String, String, bool) {
    let role = attribute_string(element, "AXRole").unwrap_or_else(|| "AXUnknown".into());
    let subrole = match protection_attribute(element, "AXSubrole", false) {
        Ok(None) => Some(String::new()),
        Ok(Some(value)) => cf_string(value.0),
        Err(_) => None,
    };
    let protected = role == "AXSecureTextField"
        || subrole
            .as_deref()
            .is_none_or(|value| value == "AXSecureTextField");
    (role, subrole.unwrap_or_default(), protected)
}

fn validate_action_target(
    element: AxUiElementRef,
    action: &UiSemanticAction,
) -> Result<(), AgentError> {
    let (_, _, protected) = control_roles(element);
    if protected {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "secure Accessibility fields cannot receive semantic actions",
            false,
        ));
    }
    if !attribute_bool(element, "AXEnabled").ok_or_else(|| {
        failure(
            AgentErrorKind::InvalidInput,
            "Cannot determine whether this Accessibility target is enabled. Inspect it again.",
            false,
        )
    })? {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "the Accessibility target is disabled",
            false,
        ));
    }
    let supported = match action {
        UiSemanticAction::Invoke => action_names(element)
            .iter()
            .any(|name| name == "AXPress" || name == "AXConfirm"),
        UiSemanticAction::Select => attribute_settable(element, "AXSelected"),
        UiSemanticAction::SetValue { .. } => {
            attribute_settable(element, "AXValue")
                && copy_attribute(element, "AXValue")
                    .is_some_and(|value| native_value_supported(value.0))
        }
        UiSemanticAction::Focus => attribute_settable(element, "AXFocused"),
        UiSemanticAction::Toggle { .. } => {
            action_names(element).iter().any(|name| name == "AXPress")
                && attribute_toggle_state(element).is_some()
        }
        UiSemanticAction::Scroll { .. } => false,
    };
    if supported {
        Ok(())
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

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
fn walk(
    element: AxUiElementRef,
    parent: Option<(Option<u32>, String)>,
    depth: u16,
    _sibling_ordinal: usize,
    inside_menu: bool,
    within_window: bool,
    config: &WalkConfig,
    state: &mut WalkState,
    output: &mut Vec<CollectedUiNode>,
) -> Result<(), AgentError> {
    if config.element_only && state.found_menu_window {
        return Ok(());
    }
    let sampling = super::native_ui_identity::sample_deadline().is_some();
    if state.visited >= 4096
        || Instant::now() >= config.deadline
        || (sampling && (state.visited >= config.max_nodes || state.read_bytes >= config.max_bytes))
    {
        state.truncated = true;
        return Ok(());
    }
    state.visited += 1;
    if sampling {
        state.read_bytes += 1;
    }
    if unsafe { AXUIElementSetMessagingTimeout(element, AX_MESSAGE_TIMEOUT_SECONDS) } != AX_SUCCESS
    {
        state.truncated = true;
        return Ok(());
    }

    let inside_menu =
        inside_menu || attribute_string(element, "AXRole").is_some_and(|role| is_menu_role(&role));
    if config.scope == UiInspectScope::Content && inside_menu {
        return Ok(());
    }
    let identity = element_identity(element, config)?;
    let within_window = within_window
        || config
            .menu_window
            .as_ref()
            .is_some_and(|target| target == &identity);
    state.found_menu_window |= within_window;
    let selected = config.menu_window.is_none() || within_window;
    let emit = selected && (config.scope != UiInspectScope::Menus || inside_menu);
    if output.len() >= config.max_nodes || Instant::now() >= config.deadline {
        state.truncated = true;
        return Ok(());
    }
    let (index, fingerprint) = if emit {
        let (mut node, strings_truncated) = read_node(
            element,
            identity.clone(),
            parent.as_ref().and_then(|(index, _)| *index),
        );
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
        let matches = super::computer_use_broker::ui_query_matches(config.query.as_ref(), &node);
        if !matches {
            (None, node.fingerprint)
        } else {
            (node.location, node.window_fingerprint) = read_node_location(element, config);
            let encoded_bytes = serde_json::to_vec(&node)
                .map_or(config.max_bytes.saturating_add(1), |encoded| encoded.len())
                .saturating_add(OBJECT_REF_BUDGET);
            if state.encoded_bytes.saturating_add(encoded_bytes) > config.max_bytes {
                state.truncated = true;
                return Ok(());
            }
            state.encoded_bytes += encoded_bytes;
            state.truncated |= strings_truncated;
            let index = output.len() as u32;
            let fingerprint = node.fingerprint.clone();
            output.push(node);
            (Some(index), fingerprint)
        }
    } else {
        (None, identity)
    };

    if selected && config.element_only {
        return Ok(());
    }
    let children = if sampling {
        let Ok(children) = protection_attribute(element, "AXChildren", false) else {
            state.truncated = true;
            return Ok(());
        };
        children
    } else {
        copy_attribute(element, "AXChildren")
    };
    let Some(children) = children else {
        return Ok(());
    };
    if unsafe { CFGetTypeID(children.0) != CFArrayGetTypeID() } {
        state.truncated = true;
        return Ok(());
    }
    let count = unsafe { CFArrayGetCount(children.0) }.max(0) as usize;
    if depth >= config.max_depth {
        state.truncated |= count > 0;
        return Ok(());
    }
    for ordinal in 0..count {
        if config.element_only && state.found_menu_window {
            return Ok(());
        }
        if output.len() >= config.max_nodes
            || Instant::now() >= config.deadline
            || sampling
                && (state.truncated
                    || state.visited >= config.max_nodes
                    || state.read_bytes >= config.max_bytes)
        {
            state.truncated = true;
            return Ok(());
        }
        let child = unsafe { CFArrayGetValueAtIndex(children.0, ordinal as isize) };
        if child.is_null() {
            state.truncated |= sampling;
            continue;
        }
        walk(
            child,
            Some((index, fingerprint.clone())),
            depth + 1,
            ordinal,
            inside_menu,
            within_window,
            config,
            state,
            output,
        )?;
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
    if fingerprint.is_none() {
        return (location, None);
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

fn read_node(
    element: AxUiElementRef,
    fingerprint: String,
    parent_index: Option<u32>,
) -> (CollectedUiNode, bool) {
    let (role, subrole, is_protected) = control_roles(element);
    let identifier = attribute_string(element, "AXIdentifier").unwrap_or_default();
    let enabled = attribute_bool(element, "AXEnabled");
    let (role, role_truncated) = bounded_string(if subrole.is_empty() {
        role
    } else {
        format!("{role}/{subrole}")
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
            .unwrap_or_default();
        let (value, truncated) = bounded_string(raw);
        ((!value.is_empty()).then_some(value), truncated)
    };
    let (value, value_truncated) = if is_protected {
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
    if !is_protected {
        let actions = action_names(element);
        if actions
            .iter()
            .any(|name| name == "AXPress" || name == "AXConfirm")
        {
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

    (
        CollectedUiNode {
            location: Default::default(),
            window_fingerprint: None,
            is_collection: matches!(role.as_str(), "AXGrid" | "AXOutline" | "AXTable"),
            native_id: (!is_protected && !identifier.is_empty() && identifier.len() <= 512)
                .then(|| identifier.clone()),
            parent_index,
            role,
            name,
            value,
            is_protected,
            enabled,
            toggle_state,
            supported_actions,
            fingerprint,
        },
        role_truncated || name_truncated || value_truncated || identifier.len() > 512,
    )
}

pub(super) fn application_by_pid(process_id: u32) -> Result<ObservedApplication, AgentError> {
    autoreleasepool(|_| unsafe {
        let application: *mut AnyObject = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: process_id as i32];
        application_identity(application)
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
            if activation_policy != 0 {
                continue;
            }
            if let Ok(identity) = application_identity(application) {
                result.push(identity);
            }
        }
        result.sort_by(|a, b| (&a.image_path, a.process_id).cmp(&(&b.image_path, b.process_id)));
        Ok(result)
    })
}

fn frontmost_application() -> Result<ObservedApplication, AgentError> {
    autoreleasepool(|_| unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let application: *mut AnyObject = msg_send![workspace, frontmostApplication];
        application_identity(application)
    })
}

unsafe fn application_identity(
    application: *mut AnyObject,
) -> Result<ObservedApplication, AgentError> {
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
        Ok(ObservedApplication {
            window_handle: 0,
            process_id: process_id as u32,
            image_path: CStr::from_ptr(utf8).to_string_lossy().into_owned(),
            process_started_at: Some(process_start(process_id as u32)?),
        })
    }
}

fn copy_attribute(element: AxUiElementRef, attribute: &str) -> Option<OwnedCf> {
    let attribute = create_string(attribute)?;
    let mut value = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &mut value) };
    (status == AX_SUCCESS && !value.is_null()).then_some(OwnedCf(value))
}

fn attribute_string(element: AxUiElementRef, attribute: &str) -> Option<String> {
    let value = copy_attribute(element, attribute)?;
    cf_string(value.0)
}

const CF_DATE_UNIX_OFFSET: f64 = 978_307_200.0;
const CF_NUMBER_DOUBLE_TYPE: i32 = 13;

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

fn attribute_bool(element: AxUiElementRef, attribute: &str) -> Option<bool> {
    let value = copy_attribute(element, attribute)?;
    if unsafe { CFGetTypeID(value.0) } != unsafe { CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(value.0) })
}

fn attribute_point(element: AxUiElementRef, attribute: &str) -> Option<CGPoint> {
    let value = copy_attribute(element, attribute)?;
    if unsafe { AXValueGetType(value.0) } != AX_VALUE_CGPOINT_TYPE {
        return None;
    }
    let mut point = CGPoint::default();
    unsafe {
        AXValueGetValue(
            value.0,
            AX_VALUE_CGPOINT_TYPE,
            (&mut point as *mut CGPoint).cast(),
        )
    }
    .then_some(point)
}

fn attribute_size(element: AxUiElementRef, attribute: &str) -> Option<CGSize> {
    let value = copy_attribute(element, attribute)?;
    if unsafe { AXValueGetType(value.0) } != AX_VALUE_CGSIZE_TYPE {
        return None;
    }
    let mut size = CGSize::default();
    unsafe {
        AXValueGetValue(
            value.0,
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

fn set_messaging_timeout(element: AxUiElementRef) -> Result<(), AgentError> {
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

fn create_string(value: &str) -> Option<OwnedCf> {
    let value = CString::new(value).ok()?;
    let string = unsafe {
        CFStringCreateWithCString(std::ptr::null(), value.as_ptr(), CF_STRING_ENCODING_UTF8)
    };
    (!string.is_null()).then_some(OwnedCf(string))
}

fn cf_string(value: CfTypeRef) -> Option<String> {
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

fn process_start(process_id: u32) -> Result<u64, AgentError> {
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
    #[ignore = "requires running Calendar and macOS Accessibility permission"]
    fn live_calendar_search_returns_window_relative_location() {
        let app = running_applications()
            .unwrap()
            .into_iter()
            .find(|app| app.image_path.ends_with("/Calendar"))
            .expect("Calendar must be running");
        let query = desk_agent_protocol::computer_use::UiInspectQuery {
            queries: vec!["AXScrollArea".into()],
            ..Default::default()
        };
        let tree = collect_application_selection(
            app.process_id,
            &app.image_path,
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
                let protected = scan_protected_controls(window, app.process_id, "selected_window")?;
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
                    ));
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
                Err(protection_scan_error("reading AXChildren failed"))
            })
            .unwrap_err();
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
            queries: vec!["AXStaticText".into()],
        };
        let found = collect_application_selection(
            app.process_id,
            &app.image_path,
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
            queries: identified.native_id.clone().into_iter().collect(),
        };
        let by_id = collect_application_selection(
            app.process_id,
            &app.image_path,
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
            queries: vec!["nonexistent-precise-query".into()],
        };
        assert!(
            collect_application_selection(
                app.process_id,
                &app.image_path,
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
        for changed in [false, true] {
            let result = AppliedUiAction::accepted(changed);
            assert!(result.verified);
            assert_eq!(result.changed, changed);
            assert!(result.summary.contains("not verified"));
            assert!(result.summary.contains("inspect_desktop_ui"));
        }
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
        assert!(result.changed);
        assert!(result.verified);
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
        assert_eq!(native_value_text(changed.0).as_deref(), Some("42.25"));
        assert!(encode_native_value(native.0, "NaN").is_err());
        assert!(!native_value_supported(unsafe { kCFBooleanTrue }));
    }
}

/// Resolve the exact native window and optional control without activating the application.
pub(super) fn background_target(
    pid: u32,
    image_path: String,
    window_fingerprint: String,
    element_fingerprint: Option<String>,
    keyboard: bool,
) -> Result<super::macos_background_input::Target, AgentError> {
    super::native_ui_identity::run(move || {
        let window = locate_action_target(pid, &image_path, &window_fingerprint)?;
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
            let element = locate_action_target(pid, &image_path, &fingerprint)?;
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
        let list = OwnedCf(unsafe { CGWindowListCopyWindowInfo(0, 0) });
        if list.0.is_null() {
            return Err(bad());
        }
        let mut candidates = Vec::new();
        for i in 0..unsafe { CFArrayGetCount(list.0) } {
            let row = unsafe { CFArrayGetValueAtIndex(list.0, i) };
            let get = |key: &str| -> CfTypeRef {
                let Some(k) = create_string(key) else {
                    return std::ptr::null();
                };
                unsafe { CFDictionaryGetValue(row, k.0) }
            };
            let number = |key: &str| -> Option<i64> {
                let v = get(key);
                if v.is_null() {
                    return None;
                }
                let mut n = 0i64;
                unsafe { CFNumberGetValue(v, 4, (&mut n as *mut i64).cast()) }.then_some(n)
            };
            let bounds = get("kCGWindowBounds");
            let mut rect = CGRect::new(&CGPoint::new(0.0, 0.0), &CGSize::new(0.0, 0.0));
            let same_bounds = !bounds.is_null()
                && unsafe { CGRectMakeWithDictionaryRepresentation(bounds, &mut rect) }
                && [
                    rect.origin.x - origin.x,
                    rect.origin.y - origin.y,
                    rect.size.width - size.width,
                    rect.size.height - size.height,
                ]
                .iter()
                .all(|d| d.abs() < 1.0);
            // Window names may be redacted without capture permission. PID,
            // layer and current geometry must still identify exactly one window.
            let name = cf_string(get("kCGWindowName"));
            if number("kCGWindowOwnerPID") == Some(i64::from(pid))
                && number("kCGWindowLayer") == Some(0)
                && same_bounds
                && name
                    .as_ref()
                    .is_none_or(|name| name.is_empty() || name == &title)
                && let Some(id) = number("kCGWindowNumber")
            {
                candidates.push(id as u32);
            }
        }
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
    fn CGRectMakeWithDictionaryRepresentation(dictionary: CfTypeRef, rect: *mut CGRect) -> bool;
    fn CGWindowListCopyWindowInfo(options: u32, relative: u32) -> CfTypeRef;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDictionaryGetValue(dictionary: CfTypeRef, key: CfTypeRef) -> CfTypeRef;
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
