//! Validate the selected UIA window before and after independent capture.
use super::*;
use desk_capture_engine::image_capture::windows_window_capture::WindowsWindowCaptureTarget;
use windows::Win32::Foundation::HWND;

pub(crate) fn resolve_window_capture_target(
    process_id: u32,
    image_path: &str,
    fingerprint: &str,
) -> Result<WindowsWindowCaptureTarget, AgentError> {
    let image_path = image_path.to_owned();
    let fingerprint = fingerprint.to_owned();
    super::super::native_ui_identity::run(move || {
        let _com = ComGuard::initialize()?;
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|_| failure("UI Automation is unavailable", false))?;
        let resolve = || {
            application::resolve_element_window(&automation, process_id, &image_path, &fingerprint)
        };
        let window = resolve()?;
        require_window_root(&window.selected.runtime_id, &window.selected.root_id)?;
        let hwnd = HWND(window.application.window_handle as *mut std::ffi::c_void);
        let mut host_pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut host_pid));
        }
        let host_started = process_start(host_pid)
            .ok_or_else(|| failure("selected window host is unavailable", false))?;
        // A logical app may occupy just one branch of the captured native frame.
        if protection::scan(&automation, window.native_root, hwnd)? {
            return Err(failure_with_kind(
                AgentErrorKind::PermissionDenied,
                "the selected window contains a visible protected UI control",
                false,
            ));
        }
        // A live host process does not prove that the logical window survived.
        resolve()?;
        let mut current_host = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut current_host));
        }
        if current_host != host_pid || process_start(host_pid) != Some(host_started) {
            return Err(failure(
                "selected window host changed during validation",
                false,
            ));
        }
        Ok(WindowsWindowCaptureTarget {
            window_handle: window.application.window_handle,
            host_process_id: host_pid,
            host_process_started_at: host_started,
        })
    })
}

fn require_window_root(selected: &[u8], root: &[u8]) -> Result<(), AgentError> {
    if selected.is_empty() || selected != root {
        return Err(failure_with_kind(
            AgentErrorKind::InvalidInput,
            "the selected reference is not the complete native window; select its window root",
            false,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_complete_nonempty_root_can_authorize_a_window_capture() {
        assert!(require_window_root(&[1, 2], &[1, 2]).is_ok());
        for (selected, root) in [
            (&[][..], &[][..]),
            (&[1, 2], &[1, 3]),
            (&[1, 2, 3], &[1, 2]),
        ] {
            let error = require_window_root(selected, root).unwrap_err();
            assert_eq!(error.kind, AgentErrorKind::InvalidInput);
        }
    }
}
