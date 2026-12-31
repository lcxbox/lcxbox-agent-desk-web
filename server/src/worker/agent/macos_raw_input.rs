//! macOS single-step raw-input fallback (`CGEvent::post(HID)` with `AI_INPUT_MARKER`).
//!
//! Covers both foreground regular applications (`scoped_window_id: None`, full
//! Click/KeyPress/TypeText/Scroll) and non-Regular single-window dialogs
//! (`scoped_window_id: Some(wid)`, Click only). Every pointer action performs
//! strict unfiltered CoreGraphics Z-order hit-testing AND system-wide
//! Accessibility `AXUIElementCopyElementAtPosition` attribution; keyboard input
//! verifies live target frontmost status and locks onto a single unprotected
//! `AXFocusedUIElement` across every `TypeText` chunk on the dedicated
//! `native_ui_identity` worker thread.

use std::time::Duration;

use core_graphics::{
    display::CGDisplay,
    event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton, ScrollEventUnit},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::{CGPoint, CGRect},
};
use desk_agent_protocol::computer_use::{
    RawInputAction, RawInputKey, RawInputModifier, RawInputMouseButton, RawInputScreenContext,
    RawInputStep,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_input_injection::macos_event::post_ai_input_event;

use super::macos_accessibility_observer::{
    AX_SUCCESS, AXUIElementCopyElementAtPosition, AXUIElementCreateApplication,
    AXUIElementCreateSystemWide, AXUIElementGetPid, OnscreenWindowInfo, OwnedCf,
    application_by_pid_scoped, attribute_string, ax_element_window_id, control_roles,
    copy_attribute, element_enclosing_window, frontmost_application,
    has_visible_blocked_credential_window, onscreen_window_list, set_messaging_timeout,
};
use super::macos_background_input::{TYPE_TEXT_CHUNK_MAX_UTF16, chunk_type_text};
use super::native_ui_identity::NativeElement;

const STEP_EVENT_DELAY: Duration = Duration::from_millis(5);
const DRAG_INTERPOLATION_STEPS: usize = 4;

/// Real effective DPI derived from a macOS display's backing scale factor.
/// Keeps raw pixel dimensions strictly separate from logical Quartz points.
pub(super) fn compute_backing_dpi(pixel_width: f64, logical_width: f64) -> (u32, u32) {
    if !pixel_width.is_finite()
        || !logical_width.is_finite()
        || logical_width <= 0.0
        || pixel_width <= 0.0
    {
        return (96, 96);
    }
    let backing_scale = (pixel_width / logical_width).clamp(1.0, 4.0);
    let dpi = (backing_scale * 96.0).round() as u32;
    (dpi, dpi)
}

/// Reject dangerous OS-level shortcuts while allowing bounded app hotkeys.
pub(super) fn validate_hotkey(
    modifiers: &[RawInputModifier],
    key: &RawInputKey,
) -> Result<CGEventFlags, AgentError> {
    if modifiers.is_empty() || modifiers.len() > 3 {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "raw input hotkey requires between 1 and 3 modifiers",
            false,
        ));
    }
    let has_meta = modifiers.contains(&RawInputModifier::Meta);
    let has_alt = modifiers.contains(&RawInputModifier::Alt);
    let has_ctrl = modifiers.contains(&RawInputModifier::Ctrl);
    if has_meta && has_alt && matches!(key, RawInputKey::Escape) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "system force-quit hotkey is blocked",
            false,
        ));
    }
    if has_meta && matches!(key, RawInputKey::Tab) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "system application-switcher hotkey is blocked",
            false,
        ));
    }
    if has_ctrl && has_alt && matches!(key, RawInputKey::Delete) {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "system secure-attention hotkey is blocked",
            false,
        ));
    }
    let mut flags = CGEventFlags::empty();
    for modifier in modifiers {
        flags |= match modifier {
            RawInputModifier::Ctrl => CGEventFlags::CGEventFlagControl,
            RawInputModifier::Alt => CGEventFlags::CGEventFlagAlternate,
            RawInputModifier::Shift => CGEventFlags::CGEventFlagShift,
            RawInputModifier::Meta => CGEventFlags::CGEventFlagCommand,
        };
    }
    Ok(flags)
}

/// Compute bounded linear interpolation points for a drag gesture.
pub(super) fn drag_points(from: CGPoint, to: CGPoint, steps: usize) -> Vec<CGPoint> {
    let steps = steps.max(1);
    (1..=steps)
        .map(|i| {
            let t = i as f64 / steps as f64;
            CGPoint::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t)
        })
        .collect()
}

fn failure(kind: AgentErrorKind, message: impl Into<String>, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

pub(super) fn has_active_display(selected_display: &str) -> bool {
    let Ok(ids) = CGDisplay::active_displays() else {
        return false;
    };
    if ids.is_empty() {
        return false;
    }
    let trimmed = selected_display.trim();
    if trimmed.is_empty() {
        return true;
    }
    ids.iter().any(|id| id.to_string() == trimmed)
}

fn resolve_display(screen: &RawInputScreenContext) -> Result<(u32, CGRect), AgentError> {
    let ids = CGDisplay::active_displays().map_err(|_| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "cannot enumerate active macOS displays for raw input",
            true,
        )
    })?;
    let mut matches = ids.into_iter().filter(|id| {
        super::collectors::screen_capture::display::reference(&id.to_string()) == screen.display
    });
    let display_id = matches.next().ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "the requested macOS display is no longer active; capture a fresh screen",
            true,
        )
    })?;
    if matches.next().is_some() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "display reference resolved ambiguously",
            true,
        ));
    }
    let bounds = CGDisplay::new(display_id).bounds();
    if ![
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
    ]
    .iter()
    .all(|v| v.is_finite())
        || bounds.size.width <= 0.0
        || bounds.size.height <= 0.0
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "active macOS display returned invalid Quartz bounds",
            true,
        ));
    }
    let expected_w = bounds.size.width.round() as u32;
    let expected_h = bounds.size.height.round() as u32;
    let (expected_dpi_x, expected_dpi_y) = CGDisplay::new(display_id)
        .display_mode()
        .map(|mode| compute_backing_dpi(mode.pixel_width() as f64, bounds.size.width))
        .unwrap_or((96, 96));
    if expected_w != screen.width
        || expected_h != screen.height
        || screen.dpi_x != expected_dpi_x
        || screen.dpi_y != expected_dpi_y
    {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "display geometry or DPI changed after the screen observation; capture a fresh screenshot",
            false,
        ));
    }
    Ok((display_id, bounds))
}

pub(super) fn map_display_point(
    bounds: CGRect,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<CGPoint, AgentError> {
    if width == 0 || height == 0 || x >= width || y >= height {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "raw input click coordinates fall outside the observed display dimensions",
            false,
        ));
    }
    Ok(CGPoint::new(
        bounds.origin.x + f64::from(x),
        bounds.origin.y + f64::from(y),
    ))
}

fn rect_contains_point(bounds: CGRect, gx: f64, gy: f64) -> bool {
    gx.is_finite()
        && gy.is_finite()
        && gx >= bounds.origin.x
        && gy >= bounds.origin.y
        && gx < bounds.origin.x + bounds.size.width
        && gy < bounds.origin.y + bounds.size.height
}

/// Unfiltered Z-order scan of on-screen CoreGraphics windows.
/// Unlike dialog catalog discovery, menubar/Dock/status layers MUST NOT be
/// skipped so any overlaying chrome occluding the target coordinate wins the hit test.
pub(super) fn topmost_window_at_point(
    windows: &[OnscreenWindowInfo],
    gx: f64,
    gy: f64,
) -> Option<&OnscreenWindowInfo> {
    windows.iter().find(|win| {
        win.layer >= 0
            && win.alpha.is_finite()
            && win.alpha > 0.0
            && rect_contains_point(win.bounds, gx, gy)
    })
}

pub(super) fn scroll_wheel2_for_horizontal(horizontal: i32) -> i32 {
    horizontal.saturating_neg()
}

pub(super) fn macos_key_code(key: &RawInputKey) -> u16 {
    match key {
        RawInputKey::Enter => 36,
        RawInputKey::Tab => 48,
        RawInputKey::Escape => 53,
        RawInputKey::Backspace => 51,
        RawInputKey::Delete => 117,
        RawInputKey::Space => 49,
        RawInputKey::ArrowUp => 126,
        RawInputKey::ArrowDown => 125,
        RawInputKey::ArrowLeft => 123,
        RawInputKey::ArrowRight => 124,
        RawInputKey::Home => 115,
        RawInputKey::End => 119,
        RawInputKey::PageUp => 116,
        RawInputKey::PageDown => 121,
    }
}

fn verify_point_target(
    target_pid: u32,
    scoped_window_id: Option<u32>,
    display_bounds: CGRect,
    gx: f64,
    gy: f64,
) -> Result<(), AgentError> {
    if has_visible_blocked_credential_window()? {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "a blocked credential or lock window is currently visible",
            false,
        ));
    }
    if !rect_contains_point(display_bounds, gx, gy) {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "target coordinate lies outside the resolved display bounds",
            false,
        ));
    }
    let windows = onscreen_window_list()?;
    let Some(top) = topmost_window_at_point(&windows, gx, gy) else {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "no visible window covers the target coordinate",
            true,
        ));
    };
    if top.owner_pid != target_pid {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the target coordinate is occluded by another application or system overlay",
            true,
        ));
    }
    if let Some(expected_wid) = scoped_window_id
        && top.window_id != expected_wid
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the target coordinate does not hit the approved scoped dialog window",
            true,
        ));
    }

    let system_wide = OwnedCf(unsafe { AXUIElementCreateSystemWide() });
    if system_wide.0.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "system-wide Accessibility element is unavailable",
            true,
        ));
    }
    set_messaging_timeout(system_wide.0)?;
    let mut hit: *const std::ffi::c_void = std::ptr::null();
    let status =
        unsafe { AXUIElementCopyElementAtPosition(system_wide.0, gx as f32, gy as f32, &mut hit) };
    if status != AX_SUCCESS || hit.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "Accessibility hit-test at target coordinate could not confirm ownership",
            true,
        ));
    }
    let hit = OwnedCf(hit);
    let mut ax_pid: libc::pid_t = 0;
    if unsafe { AXUIElementGetPid(hit.0, &mut ax_pid) } != AX_SUCCESS
        || ax_pid <= 0
        || ax_pid as u32 != target_pid
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "Accessibility hit-test element belongs to another process",
            true,
        ));
    }
    let _ = set_messaging_timeout(hit.0);
    let (_, _, protected) = control_roles(hit.0);
    if protected {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "target coordinate resolves to a protected Accessibility control",
            false,
        ));
    }
    if let Some(expected_wid) = scoped_window_id {
        let enclosing = element_enclosing_window(hit.0).ok_or_else(|| {
            failure(
                AgentErrorKind::SessionUnavailable,
                "cannot resolve enclosing AXWindow for hit-tested dialog element",
                true,
            )
        })?;
        if ax_element_window_id(enclosing.0)? != expected_wid {
            return Err(failure(
                AgentErrorKind::PermissionDenied,
                "hit-tested Accessibility element belongs to a different window",
                false,
            ));
        }
    }
    Ok(())
}

fn verify_focused_unprotected_control(
    target_pid: u32,
    expected_image_path: &str,
    expected_started_at: u64,
) -> Result<(OwnedCf, OwnedCf), AgentError> {
    if has_visible_blocked_credential_window()? {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "a blocked credential or lock window is currently visible",
            false,
        ));
    }
    let front = frontmost_application()?;
    if front.process_id != target_pid
        || front.image_path != expected_image_path
        || front.process_started_at != Some(expected_started_at)
        || front.scoped_window_id.is_some()
    {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "the approved foreground application is no longer active",
            true,
        ));
    }
    let app = OwnedCf(unsafe { AXUIElementCreateApplication(target_pid as libc::pid_t) });
    if app.0.is_null() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "cannot open Accessibility root for the foreground application",
            true,
        ));
    }
    set_messaging_timeout(app.0)?;
    let focused = copy_attribute(app.0, "AXFocusedUIElement").ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "no identifiable Accessibility control currently holds keyboard focus",
            true,
        )
    })?;
    set_messaging_timeout(focused.0)?;
    if attribute_string(focused.0, "AXRole").is_none() {
        return Err(failure(
            AgentErrorKind::SessionUnavailable,
            "focused Accessibility control did not expose a readable role",
            true,
        ));
    }
    let (_, _, protected) = control_roles(focused.0);
    if protected {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "keyboard input is blocked while focus is on a protected Accessibility field",
            false,
        ));
    }
    let window = element_enclosing_window(focused.0).ok_or_else(|| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "focused control has no identifiable enclosing Accessibility window",
            true,
        )
    })?;
    Ok((focused, window))
}

fn event_source() -> Result<CGEventSource, AgentError> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|_| {
        failure(
            AgentErrorKind::SessionUnavailable,
            "cannot create macOS HID CGEventSource",
            true,
        )
    })
}

pub(super) fn check_branch_supported_step(
    scoped_window_id: Option<u32>,
    step: &RawInputStep,
) -> Result<(), AgentError> {
    if scoped_window_id.is_some()
        && !matches!(
            step,
            RawInputStep::Click { .. }
                | RawInputStep::DoubleClick { .. }
                | RawInputStep::Hover { .. }
        )
    {
        return Err(failure(
            AgentErrorKind::UnsupportedCapability,
            "scoped non-Regular macOS dialog raw input supports Click, DoubleClick, and Hover only",
            false,
        ));
    }
    Ok(())
}

pub(super) fn apply(
    expected_process_id: u32,
    expected_image_path: &str,
    expected_process_started_at: u64,
    scoped_window_id: Option<u32>,
    action: &RawInputAction,
    check_lease: impl Fn() -> Result<(), AgentError> + Send + 'static,
) -> Result<String, AgentError> {
    check_branch_supported_step(scoped_window_id, &action.step)?;
    let expected_image_path = expected_image_path.to_owned();
    let action = action.clone();
    super::native_ui_identity::run(move || {
        let current = application_by_pid_scoped(expected_process_id, scoped_window_id)?;
        if current.process_id != expected_process_id
            || current.image_path != expected_image_path
            || current.process_started_at != Some(expected_process_started_at)
            || current.scoped_window_id != scoped_window_id
        {
            return Err(failure(
                AgentErrorKind::SessionUnavailable,
                "selected macOS application changed before raw input dispatch",
                true,
            ));
        }
        let source = event_source()?;
        match &action.step {
            RawInputStep::Click { x, y, button } => {
                let (_, bounds) = resolve_display(&action.screen)?;
                let point =
                    map_display_point(bounds, *x, *y, action.screen.width, action.screen.height)?;
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    point.x,
                    point.y,
                )?;
                let moved = CGEvent::new_mouse_event(
                    source.clone(),
                    CGEventType::MouseMoved,
                    point,
                    CGMouseButton::Left,
                )
                .map_err(|_| {
                    failure(
                        AgentErrorKind::Internal,
                        "cannot create MouseMoved event",
                        false,
                    )
                })?;
                check_lease()?;
                post_ai_input_event(&moved);
                std::thread::sleep(STEP_EVENT_DELAY);

                // Re-verify CG + AX target right before MouseDown to defend against hover/focus popups.
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    point.x,
                    point.y,
                )?;
                let (down_type, up_type, cg_button) = match button {
                    RawInputMouseButton::Primary => (
                        CGEventType::LeftMouseDown,
                        CGEventType::LeftMouseUp,
                        CGMouseButton::Left,
                    ),
                    RawInputMouseButton::Secondary => (
                        CGEventType::RightMouseDown,
                        CGEventType::RightMouseUp,
                        CGMouseButton::Right,
                    ),
                };
                let down = CGEvent::new_mouse_event(source.clone(), down_type, point, cg_button)
                    .map_err(|_| {
                        failure(
                            AgentErrorKind::Internal,
                            "cannot create MouseDown event",
                            false,
                        )
                    })?;
                let up =
                    CGEvent::new_mouse_event(source, up_type, point, cg_button).map_err(|_| {
                        failure(
                            AgentErrorKind::Internal,
                            "cannot create MouseUp event",
                            false,
                        )
                    })?;
                check_lease()?;
                post_ai_input_event(&down);
                std::thread::sleep(STEP_EVENT_DELAY);
                // Always release the button unconditionally once MouseDown has been posted.
                post_ai_input_event(&up);
                Ok(format!(
                    "dispatched one macOS HID mouse click at ({}, {}); outcome is unverified",
                    x, y
                ))
            }
            RawInputStep::DoubleClick { x, y, button } => {
                let (_, bounds) = resolve_display(&action.screen)?;
                let point =
                    map_display_point(bounds, *x, *y, action.screen.width, action.screen.height)?;
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    point.x,
                    point.y,
                )?;
                let moved = CGEvent::new_mouse_event(
                    source.clone(),
                    CGEventType::MouseMoved,
                    point,
                    CGMouseButton::Left,
                )
                .map_err(|_| {
                    failure(
                        AgentErrorKind::Internal,
                        "cannot create MouseMoved event",
                        false,
                    )
                })?;
                check_lease()?;
                post_ai_input_event(&moved);
                std::thread::sleep(STEP_EVENT_DELAY);

                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    point.x,
                    point.y,
                )?;
                let (down_type, up_type, cg_button) = match button {
                    RawInputMouseButton::Primary => (
                        CGEventType::LeftMouseDown,
                        CGEventType::LeftMouseUp,
                        CGMouseButton::Left,
                    ),
                    RawInputMouseButton::Secondary => (
                        CGEventType::RightMouseDown,
                        CGEventType::RightMouseUp,
                        CGMouseButton::Right,
                    ),
                };
                for click_state in [1i64, 2i64] {
                    let down =
                        CGEvent::new_mouse_event(source.clone(), down_type, point, cg_button)
                            .map_err(|_| {
                                failure(
                                    AgentErrorKind::Internal,
                                    "cannot create MouseDown event",
                                    false,
                                )
                            })?;
                    let up = CGEvent::new_mouse_event(source.clone(), up_type, point, cg_button)
                        .map_err(|_| {
                            failure(
                                AgentErrorKind::Internal,
                                "cannot create MouseUp event",
                                false,
                            )
                        })?;
                    down.set_integer_value_field(
                        core_graphics::event::EventField::MOUSE_EVENT_CLICK_STATE,
                        click_state,
                    );
                    up.set_integer_value_field(
                        core_graphics::event::EventField::MOUSE_EVENT_CLICK_STATE,
                        click_state,
                    );
                    check_lease()?;
                    post_ai_input_event(&down);
                    std::thread::sleep(STEP_EVENT_DELAY);
                    post_ai_input_event(&up);
                    if click_state == 1 {
                        std::thread::sleep(STEP_EVENT_DELAY);
                    }
                }
                Ok(format!(
                    "dispatched one macOS HID mouse double-click at ({}, {}); outcome is unverified",
                    x, y
                ))
            }
            RawInputStep::Hover { x, y } => {
                let (_, bounds) = resolve_display(&action.screen)?;
                let point =
                    map_display_point(bounds, *x, *y, action.screen.width, action.screen.height)?;
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    point.x,
                    point.y,
                )?;
                let moved = CGEvent::new_mouse_event(
                    source,
                    CGEventType::MouseMoved,
                    point,
                    CGMouseButton::Left,
                )
                .map_err(|_| {
                    failure(
                        AgentErrorKind::Internal,
                        "cannot create MouseMoved event",
                        false,
                    )
                })?;
                check_lease()?;
                post_ai_input_event(&moved);
                Ok(format!(
                    "dispatched one macOS HID mouse hover at ({}, {}); outcome is unverified",
                    x, y
                ))
            }
            RawInputStep::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
            } => {
                let (_, bounds) = resolve_display(&action.screen)?;
                let from = map_display_point(
                    bounds,
                    *from_x,
                    *from_y,
                    action.screen.width,
                    action.screen.height,
                )?;
                let to = map_display_point(
                    bounds,
                    *to_x,
                    *to_y,
                    action.screen.width,
                    action.screen.height,
                )?;
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    from.x,
                    from.y,
                )?;
                let (down_type, drag_type, up_type, cg_button) = match button {
                    RawInputMouseButton::Primary => (
                        CGEventType::LeftMouseDown,
                        CGEventType::LeftMouseDragged,
                        CGEventType::LeftMouseUp,
                        CGMouseButton::Left,
                    ),
                    RawInputMouseButton::Secondary => (
                        CGEventType::RightMouseDown,
                        CGEventType::RightMouseDragged,
                        CGEventType::RightMouseUp,
                        CGMouseButton::Right,
                    ),
                };
                let move_to_start = CGEvent::new_mouse_event(
                    source.clone(),
                    CGEventType::MouseMoved,
                    from,
                    cg_button,
                )
                .map_err(|_| {
                    failure(
                        AgentErrorKind::Internal,
                        "cannot create MouseMoved event",
                        false,
                    )
                })?;
                check_lease()?;
                post_ai_input_event(&move_to_start);
                std::thread::sleep(STEP_EVENT_DELAY);
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    from.x,
                    from.y,
                )?;
                let down = CGEvent::new_mouse_event(source.clone(), down_type, from, cg_button)
                    .map_err(|_| {
                        failure(
                            AgentErrorKind::Internal,
                            "cannot create MouseDown event",
                            false,
                        )
                    })?;
                check_lease()?;
                post_ai_input_event(&down);
                std::thread::sleep(STEP_EVENT_DELAY);
                let mut last = from;
                for pt in drag_points(from, to, DRAG_INTERPOLATION_STEPS) {
                    if check_lease().is_err() {
                        break;
                    }
                    if let Ok(drag) =
                        CGEvent::new_mouse_event(source.clone(), drag_type, pt, cg_button)
                    {
                        post_ai_input_event(&drag);
                        last = pt;
                        std::thread::sleep(STEP_EVENT_DELAY);
                    }
                }
                if let Ok(up) = CGEvent::new_mouse_event(source, up_type, last, cg_button) {
                    post_ai_input_event(&up);
                }
                Ok(format!(
                    "dispatched one bounded macOS HID mouse drag ({from_x}, {from_y}) -> ({to_x}, {to_y}); outcome is unverified"
                ))
            }
            RawInputStep::Hotkey { modifiers, key } => {
                let flags = validate_hotkey(modifiers, key)?;
                let _ = verify_focused_unprotected_control(
                    expected_process_id,
                    &expected_image_path,
                    expected_process_started_at,
                )?;
                let code = macos_key_code(key);
                let down =
                    CGEvent::new_keyboard_event(source.clone(), code, true).map_err(|_| {
                        failure(
                            AgentErrorKind::Internal,
                            "cannot create KeyDown event",
                            false,
                        )
                    })?;
                let up = CGEvent::new_keyboard_event(source, code, false).map_err(|_| {
                    failure(AgentErrorKind::Internal, "cannot create KeyUp event", false)
                })?;
                down.set_flags(flags);
                up.set_flags(flags);
                check_lease()?;
                post_ai_input_event(&down);
                std::thread::sleep(STEP_EVENT_DELAY);
                post_ai_input_event(&up);
                Ok(format!(
                    "dispatched one macOS HID hotkey ({modifiers:?} + {key:?}); outcome is unverified"
                ))
            }
            RawInputStep::Scroll {
                horizontal,
                vertical,
            } => {
                let (_, bounds) = resolve_display(&action.screen)?;
                let cursor = CGEvent::new(source.clone())
                    .map_err(|_| {
                        failure(
                            AgentErrorKind::SessionUnavailable,
                            "cannot query current pointer location for scroll",
                            true,
                        )
                    })?
                    .location();
                verify_point_target(
                    expected_process_id,
                    scoped_window_id,
                    bounds,
                    cursor.x,
                    cursor.y,
                )?;
                let scroll = CGEvent::new_scroll_event(
                    source,
                    ScrollEventUnit::PIXEL,
                    2,
                    *vertical,
                    scroll_wheel2_for_horizontal(*horizontal),
                    0,
                )
                .map_err(|_| {
                    failure(
                        AgentErrorKind::Internal,
                        "cannot create scroll event",
                        false,
                    )
                })?;
                check_lease()?;
                post_ai_input_event(&scroll);
                Ok(format!(
                    "dispatched one macOS HID scroll step (dx={}, dy={}); outcome is unverified",
                    horizontal, vertical
                ))
            }
            RawInputStep::KeyPress { key } => {
                let _ = verify_focused_unprotected_control(
                    expected_process_id,
                    &expected_image_path,
                    expected_process_started_at,
                )?;
                let code = macos_key_code(key);
                let down =
                    CGEvent::new_keyboard_event(source.clone(), code, true).map_err(|_| {
                        failure(
                            AgentErrorKind::Internal,
                            "cannot create KeyDown event",
                            false,
                        )
                    })?;
                let up = CGEvent::new_keyboard_event(source, code, false).map_err(|_| {
                    failure(AgentErrorKind::Internal, "cannot create KeyUp event", false)
                })?;
                check_lease()?;
                post_ai_input_event(&down);
                std::thread::sleep(STEP_EVENT_DELAY);
                post_ai_input_event(&up);
                Ok(format!(
                    "dispatched one macOS HID key press ({key:?}); outcome is unverified"
                ))
            }
            RawInputStep::TypeText { text } => {
                let mut locked_focus: Option<(OwnedCf, OwnedCf)> = None;
                let mut chunks_sent = 0usize;
                for chunk in chunk_type_text(text, TYPE_TEXT_CHUNK_MAX_UTF16) {
                    let (focused, window) = verify_focused_unprotected_control(
                        expected_process_id,
                        &expected_image_path,
                        expected_process_started_at,
                    )?;
                    if let Some((first_focused, first_window)) = &locked_focus {
                        if !focused.same_element(first_focused)
                            || !window.same_element(first_window)
                        {
                            return Err(failure(
                                AgentErrorKind::SessionUnavailable,
                                format!(
                                    "focused control changed during TypeText after {chunks_sent} chunks; stopped without retrying"
                                ),
                                false,
                            ));
                        }
                    } else {
                        locked_focus = Some((focused, window));
                    }
                    let down =
                        CGEvent::new_keyboard_event(source.clone(), 0, true).map_err(|_| {
                            failure(
                                AgentErrorKind::Internal,
                                "cannot create KeyDown event",
                                false,
                            )
                        })?;
                    let up =
                        CGEvent::new_keyboard_event(source.clone(), 0, false).map_err(|_| {
                            failure(AgentErrorKind::Internal, "cannot create KeyUp event", false)
                        })?;
                    down.set_string(chunk);
                    up.set_string(chunk);
                    down.set_flags(CGEventFlags::empty());
                    up.set_flags(CGEventFlags::empty());
                    check_lease()?;
                    post_ai_input_event(&down);
                    std::thread::sleep(STEP_EVENT_DELAY);
                    post_ai_input_event(&up);
                    chunks_sent += 1;
                    std::thread::sleep(STEP_EVENT_DELAY);
                }
                Ok(format!(
                    "dispatched macOS HID text input in {chunks_sent} chunk(s); outcome is unverified"
                ))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::geometry::CGSize;

    fn win(
        window_id: u32,
        owner_pid: u32,
        layer: i64,
        alpha: f64,
        rect: (f64, f64, f64, f64),
    ) -> OnscreenWindowInfo {
        OnscreenWindowInfo {
            window_id,
            owner_pid,
            layer,
            alpha,
            bounds: CGRect::new(&CGPoint::new(rect.0, rect.1), &CGSize::new(rect.2, rect.3)),
            window_title: None,
        }
    }

    #[test]
    fn maps_negative_origin_and_multi_monitor_coordinates() {
        let secondary = CGRect::new(&CGPoint::new(-1920.0, -120.0), &CGSize::new(1920.0, 1080.0));
        let pt = map_display_point(secondary, 10, 20, 1920, 1080).unwrap();
        assert_eq!((pt.x, pt.y), (-1910.0, -100.0));
        assert!(map_display_point(secondary, 1920, 20, 1920, 1080).is_err());
        assert!(map_display_point(secondary, 10, 1080, 1920, 1080).is_err());
    }

    #[test]
    fn unfiltered_z_order_catches_menubar_dock_and_other_app_occlusion() {
        let windows = vec![
            win(10, 1, 24, 1.0, (0.0, 0.0, 1440.0, 24.0)), // menubar
            win(11, 2, 20, 1.0, (0.0, 840.0, 1440.0, 60.0)), // Dock
            win(12, 99, 0, 1.0, (100.0, 100.0, 400.0, 300.0)), // front other app
            win(13, 50, 0, 1.0, (0.0, 0.0, 1440.0, 900.0)), // target app
        ];
        assert_eq!(
            topmost_window_at_point(&windows, 20.0, 10.0)
                .unwrap()
                .owner_pid,
            1
        );
        assert_eq!(
            topmost_window_at_point(&windows, 200.0, 860.0)
                .unwrap()
                .owner_pid,
            2
        );
        assert_eq!(
            topmost_window_at_point(&windows, 150.0, 150.0)
                .unwrap()
                .owner_pid,
            99
        );
        assert_eq!(
            topmost_window_at_point(&windows, 600.0, 400.0)
                .unwrap()
                .owner_pid,
            50
        );
    }

    #[test]
    fn scroll_horizontal_sign_is_negated_and_non_click_rejected_on_scoped_dialogs() {
        assert_eq!(scroll_wheel2_for_horizontal(120), -120);
        assert_eq!(scroll_wheel2_for_horizontal(-45), 45);
        assert_eq!(scroll_wheel2_for_horizontal(i32::MIN), i32::MAX);

        assert!(
            check_branch_supported_step(
                Some(42),
                &RawInputStep::Click {
                    x: 10,
                    y: 20,
                    button: RawInputMouseButton::Primary
                }
            )
            .is_ok()
        );
        for step in [
            RawInputStep::KeyPress {
                key: RawInputKey::Enter,
            },
            RawInputStep::TypeText { text: "abc".into() },
            RawInputStep::Scroll {
                horizontal: 0,
                vertical: -10,
            },
        ] {
            let err = check_branch_supported_step(Some(42), &step).unwrap_err();
            assert_eq!(err.kind, AgentErrorKind::UnsupportedCapability);
        }
    }

    #[test]
    fn key_codes_cover_every_raw_input_key_variant() {
        assert_eq!(macos_key_code(&RawInputKey::Enter), 36);
        assert_eq!(macos_key_code(&RawInputKey::Escape), 53);
        assert_eq!(macos_key_code(&RawInputKey::PageDown), 121);
    }

    #[test]
    fn backing_dpi_and_new_raw_input_step_guards() {
        assert_eq!(compute_backing_dpi(2880.0, 1440.0), (192, 192));
        assert_eq!(compute_backing_dpi(1920.0, 1920.0), (96, 96));
        assert_eq!(compute_backing_dpi(0.0, 1440.0), (96, 96));

        let pts = drag_points(CGPoint::new(0.0, 0.0), CGPoint::new(100.0, 200.0), 4);
        assert_eq!(pts.len(), 4);
        assert_eq!((pts[3].x, pts[3].y), (100.0, 200.0));

        assert!(validate_hotkey(&[RawInputModifier::Meta], &RawInputKey::Tab).is_err());
        assert!(
            validate_hotkey(
                &[RawInputModifier::Meta, RawInputModifier::Alt],
                &RawInputKey::Escape
            )
            .is_err()
        );
        assert!(validate_hotkey(&[], &RawInputKey::Enter).is_err());
        let ok = validate_hotkey(&[RawInputModifier::Meta], &RawInputKey::Enter).unwrap();
        assert!(ok.contains(CGEventFlags::CGEventFlagCommand));
    }
}
