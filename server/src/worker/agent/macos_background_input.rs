//! PID-only input. Experimental window-local routing is isolated here.
use core_graphics::{
    event::{CGEvent, CGEventFlags, CGEventType, EventField, ScrollEventUnit},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    background_input::{BackgroundInputAction, InputModifier, WindowInputGeometry, key_code},
};
use foreign_types::ForeignType;
use objc2::{class, msg_send, rc::autoreleasepool, runtime::AnyObject};
use objc2_foundation::NSPoint;
use std::{
    ffi::c_void,
    sync::{
        OnceLock,
        atomic::{AtomicIsize, Ordering},
    },
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;

// Soft UTF-16 code-unit threshold per CGEvent string chunk for AppKit / Carbon /
// Electron compatibility; core-graphics 0.23.2 CGEvent::set_string has no
// lower-level 20-unit truncation.
pub(super) const TYPE_TEXT_CHUNK_MAX_UTF16: usize = 20;
const TYPE_TEXT_CHUNK_DELAY: Duration = Duration::from_millis(5);
const DOUBLE_CLICK_TAP_GAP: Duration = Duration::from_millis(25);
const CLICK_SETTLE_DELAY: Duration = Duration::from_millis(35);

static NEXT_MOUSE_EVENT_NUMBER: AtomicIsize = AtomicIsize::new(1);

fn next_mouse_event_number() -> isize {
    NEXT_MOUSE_EVENT_NUMBER.fetch_add(1, Ordering::Relaxed)
}

fn mouse_event_pressure(kind: CGEventType) -> f32 {
    if matches!(kind, CGEventType::LeftMouseUp) {
        0.0
    } else {
        1.0
    }
}

pub(super) fn chunk_type_text(text: &str, max_utf16_units: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut chunk_start = 0;
    let mut chunk_utf16 = 0;

    for (idx, grapheme) in text.grapheme_indices(true) {
        let units = grapheme.encode_utf16().count();
        if chunk_utf16 > 0 && chunk_utf16 + units > max_utf16_units {
            chunks.push(&text[chunk_start..idx]);
            chunk_start = idx;
            chunk_utf16 = 0;
        }
        chunk_utf16 += units;
    }
    if chunk_start < text.len() {
        chunks.push(&text[chunk_start..]);
    }
    chunks
}

fn dispatch_type_text_chunks<E>(
    text: &str,
    mut check: impl FnMut() -> Result<(), E>,
    mut send_pair: impl FnMut(&str) -> Result<(), E>,
) -> Result<(), E> {
    for chunk in chunk_type_text(text, TYPE_TEXT_CHUNK_MAX_UTF16) {
        check()?;
        send_pair(chunk)?;
    }
    Ok(())
}

pub(super) struct Target {
    pub pid: u32,
    pub window_id: u32,
    pub origin: CGPoint,
    pub width: f64,
    pub height: f64,
    pub element_point: Option<CGPoint>,
}
// Match AppKit's CGEventRef encoding, rather than void*, so objc2's debug
// ABI validation checks the actual Objective-C signature.
#[repr(C)]
struct NativeEvent {
    _private: [u8; 0],
}
unsafe impl objc2::encode::RefEncode for NativeEvent {
    const ENCODING_REF: objc2::encode::Encoding =
        objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("__CGEvent", &[]));
}
type WindowLocation = unsafe extern "C" fn(*const c_void, CGPoint);
fn window_location() -> Option<WindowLocation> {
    static SYMBOL: OnceLock<Option<WindowLocation>> = OnceLock::new();
    *SYMBOL.get_or_init(|| unsafe {
        let p = libc::dlsym(libc::RTLD_DEFAULT, c"CGEventSetWindowLocation".as_ptr());
        (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, WindowLocation>(p))
    })
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSetLocation(event: *const c_void, point: CGPoint);
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventPostToPid(pid: i32, event: *const c_void);
}
pub(super) fn keyboard_ready() -> bool {
    unsafe { CGPreflightPostEventAccess() }
}
pub(super) fn mouse_ready() -> bool {
    keyboard_ready() && window_location().is_some()
}
fn failure(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}
fn source() -> Result<CGEventSource, AgentError> {
    CGEventSource::new(CGEventSourceStateID::Private)
        .map_err(|_| failure("Cannot create a macOS input event source"))
}
fn key(
    source: &CGEventSource,
    code: u16,
    down: bool,
    flags: CGEventFlags,
) -> Result<CGEvent, AgentError> {
    let e = CGEvent::new_keyboard_event(source.clone(), code, down)
        .map_err(|_| failure("Cannot create keyboard event"))?;
    e.set_flags(flags);
    Ok(e)
}
fn flags(modifiers: &[InputModifier]) -> CGEventFlags {
    let mut f = CGEventFlags::empty();
    for m in modifiers {
        f |= match m {
            InputModifier::Command => CGEventFlags::CGEventFlagCommand,
            InputModifier::Control => CGEventFlags::CGEventFlagControl,
            InputModifier::Option => CGEventFlags::CGEventFlagAlternate,
            InputModifier::Shift => CGEventFlags::CGEventFlagShift,
        };
    }
    f
}
fn post(event: &CGEvent, pid: u32) {
    unsafe {
        CGEventPostToPid(pid as i32, event.as_ptr().cast());
    }
}
fn mouse_event(
    kind: CGEventType,
    target: &Target,
    point: CGPoint,
    count: i64,
) -> Result<CGEvent, AgentError> {
    autoreleasepool(|_| unsafe {
        let process: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
        let uptime: f64 = msg_send![process, systemUptime];
        let event: *mut AnyObject = msg_send![class!(NSEvent),mouseEventWithType:kind as usize location:NSPoint::new(point.x,point.y) modifierFlags:1usize<<20 timestamp:uptime windowNumber:target.window_id as isize context:std::ptr::null::<AnyObject>() eventNumber:next_mouse_event_number() clickCount:count as isize pressure:mouse_event_pressure(kind)];
        if event.is_null() {
            return Err(failure("Cannot construct a window mouse event"));
        }
        let raw: *mut NativeEvent = msg_send![event, CGEvent];
        if raw.is_null() {
            return Err(failure("NSEvent returned no CGEvent"));
        }
        let event = CGEvent::from_ptr(
            core_foundation::base::CFRetain(raw.cast())
                .cast_mut()
                .cast(),
        );
        CGEventSetLocation(event.as_ptr().cast(), point);
        event.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
            target.window_id as i64,
        );
        event.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            target.window_id as i64,
        );
        event.set_integer_value_field(EventField::MOUSE_EVENT_SUB_TYPE, 3);
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, 0);
        window_location().ok_or_else(|| {
            failure("Background mouse window routing is unavailable on this macOS version")
        })?(
            event.as_ptr().cast(),
            CGPoint::new(point.x - target.origin.x, point.y - target.origin.y),
        );
        Ok(event)
    })
}
// Screenshot pixels map to Quartz points only at the native input boundary.
fn pixel_axis(origin: f64, size: f64, pixels: u32, value: u32) -> Result<f64, AgentError> {
    if pixels == 0 || value >= pixels {
        return Err(failure(
            "Mouse position is outside the screenshot pixel dimensions; use 0 <= x < width and 0 <= y < height",
        ));
    }
    Ok(origin + size * f64::from(value) / f64::from(pixels))
}

pub(super) fn validate(
    target: &Target,
    input: &BackgroundInputAction,
    geometry: Option<&WindowInputGeometry>,
) -> Result<Option<CGPoint>, AgentError> {
    input.validate().map_err(failure)?;
    if !keyboard_ready() {
        return Err(failure("macOS event-posting permission is missing"));
    }
    let Some((position, _)) = input.locator() else {
        return Ok(None);
    };
    if !mouse_ready() {
        return Err(failure(
            "Background mouse routing is unavailable; keyboard and semantic UI remain separate capabilities",
        ));
    }
    let point = if let Some(p) = position {
        let g=geometry.ok_or_else(|| failure("Read this window's screenshot before coordinate input. Scroll requires screenshot position {x,y}"))?;
        if g.width_millipoints != (target.width * 1000.0).round() as u64
            || g.height_millipoints != (target.height * 1000.0).round() as u64
        {
            return Err(failure(
                "Window size changed since the screenshot; capture it again before coordinate input",
            ));
        }
        CGPoint::new(
            pixel_axis(target.origin.x, target.width, g.width_pixels, p.x)?,
            pixel_axis(target.origin.y, target.height, g.height_pixels, p.y)?,
        )
    } else {
        target
            .element_point
            .ok_or_else(|| failure("Mouse element has no current position"))?
    };
    if !point.x.is_finite()
        || !point.y.is_finite()
        || point.x < target.origin.x
        || point.y < target.origin.y
        || point.x >= target.origin.x + target.width
        || point.y >= target.origin.y + target.height
    {
        return Err(failure("Mouse position is outside the current window"));
    }
    Ok(Some(point))
}
#[cfg(test)]
pub(super) fn apply(
    target: &Target,
    input: &BackgroundInputAction,
    geometry: Option<&WindowInputGeometry>,
    check: impl Fn() -> Result<(), AgentError>,
) -> Result<(usize, Option<serde_json::Value>), AgentError> {
    apply_with_effect(target, input, geometry, check).map_err(|(error, _)| error)
}

pub(super) fn apply_with_effect(
    target: &Target,
    input: &BackgroundInputAction,
    geometry: Option<&WindowInputGeometry>,
    check: impl Fn() -> Result<(), AgentError>,
) -> Result<(usize, Option<serde_json::Value>), (AgentError, bool)> {
    let point = validate(target, input, geometry).map_err(|e| (e, false))?;
    tracing::debug!(pid=target.pid, window_id=target.window_id, action=?input.kind(), "dispatching macOS background input");
    let source = source().map_err(|e| (e, false))?;
    let sent = std::cell::Cell::new(0usize);
    let pair = |down: CGEvent, up: CGEvent| -> Result<(), AgentError> {
        check()?;
        post(&down, target.pid);
        sent.set(sent.get() + 1);
        std::thread::sleep(Duration::from_millis(20));
        post(&up, target.pid);
        sent.set(sent.get() + 1);
        Ok(())
    };
    let result = (|| {
        match input {
            BackgroundInputAction::TypeText { text } => {
                dispatch_type_text_chunks(text, &check, |chunk| {
                    let down = key(&source, 0, true, CGEventFlags::empty())?;
                    let up = key(&source, 0, false, CGEventFlags::empty())?;
                    // Keep identical chunk strings on both down and up events for AppKit/Electron consumers.
                    down.set_string(chunk);
                    up.set_string(chunk);
                    post(&down, target.pid);
                    sent.set(sent.get() + 1);
                    std::thread::sleep(TYPE_TEXT_CHUNK_DELAY);
                    post(&up, target.pid);
                    sent.set(sent.get() + 1);
                    Ok(())
                })?;
            }
            BackgroundInputAction::KeyPress {
                key: name,
                modifiers,
            } => pair(
                key(&source, key_code(name).unwrap(), true, flags(modifiers))?,
                key(
                    &source,
                    key_code(name).unwrap(),
                    false,
                    CGEventFlags::empty(),
                )?,
            )?,
            BackgroundInputAction::Click { .. } | BackgroundInputAction::DoubleClick { .. } => {
                let taps = if matches!(input, BackgroundInputAction::DoubleClick { .. }) {
                    2
                } else {
                    1
                };
                for count in 1..=taps {
                    if count > 1 {
                        check()?;
                        std::thread::sleep(DOUBLE_CLICK_TAP_GAP);
                    }
                    pair(
                        mouse_event(CGEventType::LeftMouseDown, target, point.unwrap(), count)?,
                        mouse_event(CGEventType::LeftMouseUp, target, point.unwrap(), count)?,
                    )?;
                }
                check()?;
                std::thread::sleep(CLICK_SETTLE_DELAY);
            }
            BackgroundInputAction::Scroll {
                horizontal,
                vertical,
                ..
            } => {
                check()?;
                let p = point.unwrap();
                let moved = mouse_event(CGEventType::MouseMoved, target, p, 0)?;
                post(&moved, target.pid);
                sent.set(sent.get() + 1);
                std::thread::sleep(Duration::from_millis(100));
                let event = CGEvent::new_scroll_event(
                    source.clone(),
                    ScrollEventUnit::PIXEL,
                    2,
                    *vertical,
                    *horizontal,
                    0,
                )
                .map_err(|_| failure("Cannot create scroll event"))?;
                unsafe {
                    CGEventSetLocation(event.as_ptr().cast(), p);
                }
                event.set_flags(CGEventFlags::CGEventFlagCommand);
                for field in [
                    EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER,
                    EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
                    51,
                ] {
                    event.set_integer_value_field(field, target.window_id as i64);
                }
                unsafe {
                    window_location().unwrap()(
                        event.as_ptr().cast(),
                        CGPoint::new(p.x - target.origin.x, p.y - target.origin.y),
                    );
                }
                check()?;
                post(&event, target.pid);
                sent.set(sent.get() + 1);
            }
        }
        Ok(())
    })();
    let sent = sent.get();
    result.map_err(|mut e: AgentError| {
        e.message = format!(
            "{}; {sent} input events dispatched. Read the current UI before deciding the next action.",
            e.message
        );
        (e, sent > 0)
    })?;
    let last_scroll = match input {
        BackgroundInputAction::Scroll {
            horizontal,
            vertical,
            ..
        } => {
            let p = point.unwrap();
            let g = geometry.unwrap();
            Some(scroll_receipt(target, p, g, *horizontal, *vertical))
        }
        _ => None,
    };
    Ok((sent, last_scroll))
}

fn scroll_receipt(
    target: &Target,
    point: CGPoint,
    geometry: &WindowInputGeometry,
    horizontal: i32,
    vertical: i32,
) -> serde_json::Value {
    // Convert the dispatched native point back to the original screenshot pixel space.
    serde_json::json!({
        "position": {
            "x": ((point.x - target.origin.x) * f64::from(geometry.width_pixels) / target.width).round() as u32,
            "y": ((point.y - target.origin.y) * f64::from(geometry.height_pixels) / target.height).round() as u32
        },
        "horizontal_pixels": horizontal,
        "vertical_pixels": vertical
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scroll_receipt_uses_dispatched_native_point_in_screenshot_pixels() {
        let target = Target {
            pid: 1,
            window_id: 2,
            origin: CGPoint::new(-1000.0, 100.0),
            width: 640.0,
            height: 400.0,
            element_point: None,
        };
        let geometry = WindowInputGeometry {
            width_pixels: 1280,
            height_pixels: 800,
            width_millipoints: 640000,
            height_millipoints: 400000,
        };
        let receipt = scroll_receipt(&target, CGPoint::new(-800.0, 250.0), &geometry, 0, -400);
        assert_eq!(receipt["position"], serde_json::json!({"x":400,"y":300}));
        assert_eq!(receipt["vertical_pixels"], -400);
    }
    #[test]
    fn screenshot_pixels_convert_without_normalized_coordinate_assumptions() {
        assert_eq!(pixel_axis(-1000.0, 640.0, 640, 0).unwrap(), -1000.0);
        assert_eq!(pixel_axis(-1000.0, 640.0, 640, 500).unwrap(), -500.0);
        assert_eq!(pixel_axis(200.0, 935.0, 935, 85).unwrap(), 285.0);
        assert_eq!(pixel_axis(200.0, 640.0, 1280, 1000).unwrap(), 700.0);
        assert!(pixel_axis(0.0, 640.0, 640, 640).is_err());
        assert!(pixel_axis(0.0, 640.0, 0, 0).is_err());
    }
    #[test]
    fn chunk_type_text_respects_utf16_limit_without_splitting_graphemes() {
        let len_19 = "a".repeat(19);
        assert_eq!(chunk_type_text(&len_19, 20), vec![len_19.as_str()]);
        let len_20 = "a".repeat(20);
        assert_eq!(chunk_type_text(&len_20, 20), vec![len_20.as_str()]);
        let len_21 = "a".repeat(21);
        assert_eq!(
            chunk_type_text(&len_21, 20),
            vec![&len_21[..20], &len_21[20..]]
        );

        let mixed = "中文🙂👨‍👩‍👧‍👦🇨🇳👋🏽abc";
        let chunks = chunk_type_text(mixed, TYPE_TEXT_CHUNK_MAX_UTF16);
        assert_eq!(chunks.concat(), mixed);
        assert!(chunks.iter().all(|c| {
            c.encode_utf16().count() <= TYPE_TEXT_CHUNK_MAX_UTF16 && c.graphemes(true).count() >= 1
        }));
        // Each extended grapheme stays atomic and surrogate pairs / ZWJ sequences are never split.
        assert!(chunks.contains(&"中文🙂👨‍👩‍👧‍👦🇨🇳"));
        assert!(chunks.contains(&"👋🏽abc"));

        let oversized = format!("e{}", "\u{0301}".repeat(24));
        assert!(oversized.encode_utf16().count() > TYPE_TEXT_CHUNK_MAX_UTF16);
        assert_eq!(
            chunk_type_text(&oversized, TYPE_TEXT_CHUNK_MAX_UTF16),
            vec![oversized.as_str()]
        );
        let surrounded = format!("ab{oversized}cd");
        assert_eq!(
            chunk_type_text(&surrounded, TYPE_TEXT_CHUNK_MAX_UTF16),
            vec!["ab", oversized.as_str(), "cd"]
        );

        let controls = "first\nsecond\r\nthird\rfourth\tfifth-0123456789";
        let control_chunks = chunk_type_text(controls, TYPE_TEXT_CHUNK_MAX_UTF16);
        assert_eq!(control_chunks.concat(), controls);
        assert!(control_chunks.len() >= 2);

        let max_text = "x".repeat(16 * 1024);
        let max_chunks = chunk_type_text(&max_text, TYPE_TEXT_CHUNK_MAX_UTF16);
        assert_eq!(max_chunks.concat(), max_text);
        assert!(
            max_chunks
                .iter()
                .all(|c| c.encode_utf16().count() <= TYPE_TEXT_CHUNK_MAX_UTF16)
        );
    }
    #[test]
    fn type_text_cancellation_before_chunk_stops_without_replay_and_keeps_exact_sent_count() {
        let text = "a".repeat(90); // 5 chunks of [20, 20, 20, 20, 10]
        let mut checks = 0usize;
        let mut sent = 0usize;
        let mut sent_chunks = Vec::new();
        let res = dispatch_type_text_chunks(
            &text,
            || {
                checks += 1;
                if checks == 3 {
                    Err("cancelled before chunk 3")
                } else {
                    Ok(())
                }
            },
            |chunk| {
                // Paired down + up accounting matches apply(): +2 per started chunk.
                sent += 1;
                sent += 1;
                sent_chunks.push(chunk.to_owned());
                Ok(())
            },
        );
        assert_eq!(res, Err("cancelled before chunk 3"));
        assert_eq!(sent_chunks.len(), 2);
        assert_eq!(sent, 4);
        assert_eq!(sent_chunks.concat(), "a".repeat(40));
    }
    #[test]
    fn mouse_event_pressure_releases_on_left_mouse_up_and_event_numbers_increment() {
        assert_eq!(mouse_event_pressure(CGEventType::LeftMouseDown), 1.0);
        assert_eq!(mouse_event_pressure(CGEventType::LeftMouseUp), 0.0);
        let first = next_mouse_event_number();
        let second = next_mouse_event_number();
        assert!(second > first);
    }
}
