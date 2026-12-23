//! Windows-only, single-step raw-input fallback.
//!
//! This adapter never accepts native handles, arbitrary virtual-key codes,
//! modifiers, scripts, or action batches. The caller supplies one fresh
//! Application ObjectRef plus the exact display facts returned by the latest
//! screen observation. Preflight rechecks foreground PID, owner-selected
//! monitor, physical dimensions, and DPI immediately before `SendInput`.

use desk_agent_protocol::computer_use::{
    RawInputAction, RawInputKey, RawInputMouseButton, RawInputStep,
};
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_capture_engine::image_capture::monitors::find_monitor_by_device_name;
use desk_input_injection::windows_event::mark_ai_input;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromWindow};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    SendInput, VIRTUAL_KEY, VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT,
    VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RawInputPreflight {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

pub(super) fn preflight(
    expected_window_handle: isize,
    expected_process_id: u32,
    expected_process_started_at: u64,
    selected_display: &str,
    action: &RawInputAction,
) -> Result<RawInputPreflight, AgentError> {
    if selected_display.is_empty()
        || super::collectors::screen_capture::display::reference(selected_display)
            != action.screen.display
    {
        return Err(failure(
            AgentErrorKind::PermissionDenied,
            "raw input requires the exact current owner-selected display",
            false,
        ));
    }
    let foreground = super::windows_uia_observer::resolve_foreground_application()?;
    if foreground.window_handle != expected_window_handle
        || foreground.process_id != expected_process_id
    {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "foreground application window identity changed after observation",
            false,
        ));
    }
    if foreground.process_started_at != expected_process_started_at {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "foreground application process incarnation changed after observation",
            false,
        ));
    }

    let monitor = find_monitor_by_device_name(selected_display)
        .map_err(|error| failure(AgentErrorKind::SessionUnavailable, &error.to_string(), true))?
        .ok_or_else(|| {
            failure(
                AgentErrorKind::SessionUnavailable,
                "the owner-selected display is no longer attached",
                true,
            )
        })?;
    let hwnd = windows::Win32::Foundation::HWND(foreground.window_handle as *mut std::ffi::c_void);
    let foreground_monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
    if foreground_monitor == HMONITOR::default()
        || foreground_monitor.0 as isize != monitor.hmonitor_raw
    {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "foreground application is no longer on the observed display",
            false,
        ));
    }
    let width = monitor.rect.right.saturating_sub(monitor.rect.left) as u32;
    let height = monitor.rect.bottom.saturating_sub(monitor.rect.top) as u32;
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi = if dpi == 0 { 96 } else { dpi };
    if width != action.screen.width
        || height != action.screen.height
        || dpi != action.screen.dpi_x
        || dpi != action.screen.dpi_y
    {
        return Err(failure(
            AgentErrorKind::InvalidInput,
            "display geometry or DPI changed after the screen observation",
            false,
        ));
    }
    Ok(RawInputPreflight {
        left: monitor.rect.left,
        top: monitor.rect.top,
        width,
        height,
    })
}

pub(super) fn apply(
    expected_window_handle: isize,
    expected_process_id: u32,
    expected_process_started_at: u64,
    selected_display: &str,
    action: &RawInputAction,
) -> Result<String, AgentError> {
    let screen = preflight(
        expected_window_handle,
        expected_process_id,
        expected_process_started_at,
        selected_display,
        action,
    )?;
    let inputs = build_inputs(&screen, &action.step)?;
    let expected = inputs.len() as u32;
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent != expected {
        let code = unsafe { GetLastError().0 };
        return Err(failure(
            AgentErrorKind::Internal,
            &format!("SendInput accepted {sent}/{expected} events; GetLastError={code}"),
            true,
        ));
    }
    // This is a fresh post-action observation, not semantic verification. It
    // proves only that the exact foreground target and coordinate space still
    // exist; the orchestrator must observe UI/screen state again before
    // deciding that the requested business outcome occurred.
    preflight(
        expected_window_handle,
        expected_process_id,
        expected_process_started_at,
        selected_display,
        action,
    )?;
    Ok(format!(
        "one {} raw-input fallback step was injected; foreground/display/DPI remained current but application state is unverified",
        step_name(&action.step)
    ))
}

fn build_inputs(screen: &RawInputPreflight, step: &RawInputStep) -> Result<Vec<INPUT>, AgentError> {
    match step {
        RawInputStep::Click { x, y, button } => {
            if *x >= screen.width || *y >= screen.height {
                return Err(failure(
                    AgentErrorKind::InvalidInput,
                    "raw input click is outside the current display",
                    false,
                ));
            }
            let (nx, ny) = absolute_normalized(screen.left + *x as i32, screen.top + *y as i32);
            let mut movement = INPUT {
                r#type: INPUT_MOUSE,
                ..Default::default()
            };
            movement.Anonymous.mi.dx = nx;
            movement.Anonymous.mi.dy = ny;
            movement.Anonymous.mi.dwFlags =
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
            mark_ai_input(&mut movement);

            let (down_flag, up_flag) = match button {
                RawInputMouseButton::Primary => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                RawInputMouseButton::Secondary => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            };
            let mut down = INPUT {
                r#type: INPUT_MOUSE,
                ..Default::default()
            };
            down.Anonymous.mi.dwFlags = down_flag;
            mark_ai_input(&mut down);
            let mut up = INPUT {
                r#type: INPUT_MOUSE,
                ..Default::default()
            };
            up.Anonymous.mi.dwFlags = up_flag;
            mark_ai_input(&mut up);
            Ok(vec![movement, down, up])
        }
        RawInputStep::KeyPress { key } => {
            let virtual_key = raw_key(*key);
            let mut down = INPUT {
                r#type: INPUT_KEYBOARD,
                ..Default::default()
            };
            down.Anonymous.ki.wVk = virtual_key;
            mark_ai_input(&mut down);
            let mut up = down;
            up.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
            mark_ai_input(&mut up);
            Ok(vec![down, up])
        }
        RawInputStep::TypeText { text } => {
            let mut inputs = Vec::with_capacity(text.encode_utf16().count() * 2);
            for unit in text.encode_utf16() {
                let mut down = INPUT {
                    r#type: INPUT_KEYBOARD,
                    ..Default::default()
                };
                down.Anonymous.ki.wScan = unit;
                down.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE;
                mark_ai_input(&mut down);
                let mut up = down;
                up.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                mark_ai_input(&mut up);
                inputs.extend([down, up]);
            }
            Ok(inputs)
        }
        RawInputStep::Scroll {
            horizontal,
            vertical,
        } => {
            let mut inputs = Vec::with_capacity(2);
            if *vertical != 0 {
                let mut input = INPUT {
                    r#type: INPUT_MOUSE,
                    ..Default::default()
                };
                input.Anonymous.mi.dwFlags = MOUSEEVENTF_WHEEL;
                input.Anonymous.mi.mouseData = *vertical as u32;
                mark_ai_input(&mut input);
                inputs.push(input);
            }
            if *horizontal != 0 {
                let mut input = INPUT {
                    r#type: INPUT_MOUSE,
                    ..Default::default()
                };
                input.Anonymous.mi.dwFlags = MOUSEEVENTF_HWHEEL;
                input.Anonymous.mi.mouseData = *horizontal as u32;
                mark_ai_input(&mut input);
                inputs.push(input);
            }
            Ok(inputs)
        }
    }
}

fn absolute_normalized(x: i32, y: i32) -> (i32, i32) {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    absolute_normalized_for_virtual_desktop(x, y, left, top, width, height)
}

fn absolute_normalized_for_virtual_desktop(
    x: i32,
    y: i32,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let span_x = (width - 1).max(1) as i64;
    let span_y = (height - 1).max(1) as i64;
    let nx = ((x - left) as i64 * 65_535 + span_x / 2) / span_x;
    let ny = ((y - top) as i64 * 65_535 + span_y / 2) / span_y;
    (nx.clamp(0, 65_535) as i32, ny.clamp(0, 65_535) as i32)
}

fn raw_key(key: RawInputKey) -> VIRTUAL_KEY {
    match key {
        RawInputKey::Enter => VK_RETURN,
        RawInputKey::Tab => VK_TAB,
        RawInputKey::Escape => VK_ESCAPE,
        RawInputKey::Backspace => VK_BACK,
        RawInputKey::Delete => VK_DELETE,
        RawInputKey::Space => VK_SPACE,
        RawInputKey::ArrowUp => VK_UP,
        RawInputKey::ArrowDown => VK_DOWN,
        RawInputKey::ArrowLeft => VK_LEFT,
        RawInputKey::ArrowRight => VK_RIGHT,
        RawInputKey::Home => VK_HOME,
        RawInputKey::End => VK_END,
        RawInputKey::PageUp => VK_PRIOR,
        RawInputKey::PageDown => VK_NEXT,
    }
}

fn step_name(step: &RawInputStep) -> &'static str {
    match step {
        RawInputStep::Click { .. } => "click",
        RawInputStep::KeyPress { .. } => "key",
        RawInputStep::TypeText { .. } => "type-text",
        RawInputStep::Scroll { .. } => "scroll",
    }
}

fn failure(kind: AgentErrorKind, message: &str, retryable: bool) -> AgentError {
    AgentError {
        kind,
        message: message.to_string(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_virtual_desktop_origin_maps_exactly() {
        assert_eq!(
            absolute_normalized_for_virtual_desktop(-1920, 0, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            absolute_normalized_for_virtual_desktop(1919, 1079, -1920, 0, 3840, 1080),
            (65_535, 65_535)
        );
    }

    fn marked_inputs(step: RawInputStep) -> Vec<INPUT> {
        use desk_input_injection::windows_event::AI_INPUT_MARKER;
        let screen = RawInputPreflight {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let inputs = build_inputs(&screen, &step).unwrap();
        for input in &inputs {
            let marker = match input.r#type {
                INPUT_MOUSE => unsafe { input.Anonymous.mi.dwExtraInfo },
                INPUT_KEYBOARD => unsafe { input.Anonymous.ki.dwExtraInfo },
                _ => panic!("unexpected input type"),
            };
            assert_eq!(marker, AI_INPUT_MARKER);
        }
        inputs
    }

    #[test]
    fn clicks_move_then_press_and_release_the_selected_button() {
        for (button, down, up) in [
            (
                RawInputMouseButton::Primary,
                MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP,
            ),
            (
                RawInputMouseButton::Secondary,
                MOUSEEVENTF_RIGHTDOWN,
                MOUSEEVENTF_RIGHTUP,
            ),
        ] {
            let inputs = marked_inputs(RawInputStep::Click {
                x: 50,
                y: 30,
                button,
            });
            assert_eq!(inputs.len(), 3);
            assert!(inputs.iter().all(|i| i.r#type == INPUT_MOUSE));
            let movement = unsafe { inputs[0].Anonymous.mi };
            assert_eq!((movement.dx, movement.dy), absolute_normalized(50, 30));
            assert_eq!(
                movement.dwFlags,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            );
            assert_eq!(unsafe { inputs[1].Anonymous.mi.dwFlags }, down);
            assert_eq!(unsafe { inputs[2].Anonymous.mi.dwFlags }, up);
        }
    }

    #[test]
    fn key_press_releases_the_same_virtual_key() {
        let inputs = marked_inputs(RawInputStep::KeyPress {
            key: RawInputKey::Enter,
        });
        assert_eq!(inputs.len(), 2);
        for (input, flags) in inputs.iter().zip([Default::default(), KEYEVENTF_KEYUP]) {
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            let key = unsafe { input.Anonymous.ki };
            assert_eq!(key.wVk, VK_RETURN);
            assert_eq!(key.dwFlags, flags);
        }
    }

    #[test]
    fn typed_text_uses_ai_marked_unicode_pairs() {
        let text = "A中😀";
        let inputs = marked_inputs(RawInputStep::TypeText { text: text.into() });
        assert_eq!(inputs.len(), 8);
        for ([down, up], unit) in inputs.as_chunks::<2>().0.iter().zip(text.encode_utf16()) {
            for (input, flags) in [
                (down, KEYEVENTF_UNICODE),
                (up, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
            ] {
                assert_eq!(input.r#type, INPUT_KEYBOARD);
                let key = unsafe { input.Anonymous.ki };
                assert_eq!(key.wScan, unit);
                assert_eq!(key.dwFlags, flags);
            }
        }
    }

    #[test]
    fn scroll_preserves_axis_order_and_signed_deltas() {
        let inputs = marked_inputs(RawInputStep::Scroll {
            horizontal: 120,
            vertical: -240,
        });
        assert_eq!(inputs.len(), 2);
        for (input, (axis, delta)) in inputs
            .iter()
            .zip([(MOUSEEVENTF_WHEEL, -240), (MOUSEEVENTF_HWHEEL, 120)])
        {
            assert_eq!(input.r#type, INPUT_MOUSE);
            let mouse = unsafe { input.Anonymous.mi };
            assert_eq!(mouse.dwFlags, axis);
            assert_eq!(mouse.mouseData as i32, delta);
        }
    }

    /// Run only from a production SessionWorker attached to the visible test
    /// desktop. The exact foreground PID/display/geometry/DPI are supplied by
    /// the harness after the owner opens the fixture application. Escape is a
    /// bounded, non-text key used to prove the real marked SendInput path.
    #[test]
    #[ignore = "requires a visible interactive Windows desktop and explicit fixture environment"]
    fn live_foreground_fixture_executes_one_marked_step_and_reobserves() {
        let process_id = std::env::var("LAD_RAW_INPUT_TEST_FOREGROUND_PID")
            .expect("foreground PID")
            .parse::<u32>()
            .expect("numeric PID");
        let display = std::env::var("LAD_RAW_INPUT_TEST_DISPLAY").expect("selected display");
        let width = std::env::var("LAD_RAW_INPUT_TEST_WIDTH")
            .expect("display width")
            .parse::<u32>()
            .expect("numeric width");
        let height = std::env::var("LAD_RAW_INPUT_TEST_HEIGHT")
            .expect("display height")
            .parse::<u32>()
            .expect("numeric height");
        let dpi = std::env::var("LAD_RAW_INPUT_TEST_DPI")
            .expect("foreground DPI")
            .parse::<u32>()
            .expect("numeric DPI");
        let action = RawInputAction {
            screen: desk_agent_protocol::computer_use::RawInputScreenContext {
                display: super::super::collectors::screen_capture::display::reference(&display),
                width,
                height,
                dpi_x: dpi,
                dpi_y: dpi,
            },
            observation_id: None,
            step: RawInputStep::KeyPress {
                key: RawInputKey::Escape,
            },
        };
        let foreground = super::super::windows_uia_observer::resolve_foreground_application()
            .expect("foreground application identity");
        assert_eq!(foreground.process_id, process_id, "foreground PID changed");
        let summary = apply(
            foreground.window_handle,
            process_id,
            foreground.process_started_at,
            &display,
            &action,
        )
        .expect("one live raw input step");
        assert!(summary.contains("unverified"));
    }
}
