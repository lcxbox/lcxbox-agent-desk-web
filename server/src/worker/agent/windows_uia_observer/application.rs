//! Windows application discovery and process lifetime validation.

use super::*;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GA_ROOT, GetAncestor, IsWindowVisible};
use windows::core::BOOL;

pub(crate) fn resolve_foreground_application() -> Result<WindowsForegroundApplication, AgentError> {
    let hwnd = unsafe { GetForegroundWindow() };
    application_by_window(hwnd.0 as isize)
}

/// Application references bind a process lifetime, independently of any window.
pub(crate) fn application_by_process(
    process_id: u32,
) -> Result<WindowsForegroundApplication, AgentError> {
    require_current_session(process_id)?;
    let started = process_start(process_id)
        .ok_or_else(|| failure("the selected application process disappeared", false))?;
    let image_path = process_image(process_id)
        .ok_or_else(|| failure("cannot resolve the selected application image", false))?;
    if process_start(process_id) != Some(started) {
        return Err(failure("the selected application restarted", false));
    }
    Ok(WindowsForegroundApplication {
        window_handle: 0,
        process_id,
        image_path,
        process_started_at: started,
    })
}

pub(crate) fn application_by_window(
    window_handle: isize,
) -> Result<WindowsForegroundApplication, AgentError> {
    window_application(window_handle, |hwnd, host| {
        let _com = ComGuard::initialize()?;
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|_| failure("Windows UI Automation is unavailable", true))?;
        let root = unsafe { automation.ElementFromHandle(hwnd) }
            .map_err(|_| failure("the foreground window has no UI Automation root", true))?;
        let walker = unsafe { automation.ControlViewWalker() }
            .map_err(|_| failure("cannot create a UI Automation tree walker", true))?;
        Ok(current_hosted_root(&root, &walker, host)?.0)
    })
}

pub(super) fn window_application(
    window_handle: isize,
    resolve_hosted: impl FnOnce(HWND, u32) -> Result<u32, AgentError>,
) -> Result<WindowsForegroundApplication, AgentError> {
    let hwnd = HWND(window_handle as *mut std::ffi::c_void);
    if hwnd.0.is_null() {
        return Err(failure("the selected window disappeared", true));
    }
    let mut host_process_id = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut host_process_id)) };
    require_current_session(host_process_id)?;
    let host_started = process_start(host_process_id)
        .ok_or_else(|| failure("cannot identify the window host lifetime", false))?;
    let host_image_path = process_image(host_process_id)
        .ok_or_else(|| failure("cannot resolve the foreground process image", true))?;
    let (process_id, image_path) =
        if executable_name(&host_image_path).eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            let process_id = resolve_hosted(hwnd, host_process_id)?;
            let image_path = process_image(process_id).ok_or_else(|| {
                failure(
                    "cannot resolve the hosted foreground application image",
                    false,
                )
            })?;
            (process_id, image_path)
        } else {
            (host_process_id, host_image_path)
        };
    let process_started_at = process_start(process_id).ok_or_else(|| {
        failure(
            "cannot bind the foreground application to its process incarnation",
            false,
        )
    })?;
    require_current_session(process_id)?;
    let mut current_host = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut current_host)) };
    if current_host != host_process_id || process_start(current_host) != Some(host_started) {
        return Err(failure(
            "the selected window host changed during inspection",
            false,
        ));
    }
    Ok(WindowsForegroundApplication {
        window_handle: hwnd.0 as isize,
        process_id,
        image_path,
        process_started_at,
    })
}

fn require_current_session(process_id: u32) -> Result<(), AgentError> {
    let mut expected = 0;
    let mut actual = 0;
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut expected)
            .and_then(|_| ProcessIdToSessionId(process_id, &mut actual))
    }
    .map_err(|_| failure("cannot identify the selected application session", false))?;
    validate_session(expected, actual)
}

fn validate_session(expected: u32, actual: u32) -> Result<(), AgentError> {
    if expected == 0 || actual != expected {
        return Err(failure(
            "the selected application is outside the interactive session",
            false,
        ));
    }
    Ok(())
}

/// Enumerate only window metadata; do not project unselected application contents.
pub(crate) fn running_applications() -> Result<(Vec<WindowsForegroundApplication>, bool), AgentError>
{
    super::super::native_ui_identity::run(|| {
        let mut windows = WindowEnumeration::default();
        unsafe {
            EnumWindows(
                Some(collect_window),
                LPARAM((&mut windows as *mut WindowEnumeration) as isize),
            )
        }
        .map_err(|_| failure("cannot enumerate application windows", false))?;
        let mut applications = Vec::new();
        let deadline = Instant::now() + HARD_DEADLINE;
        for window in windows.handles {
            if Instant::now() >= deadline {
                windows.truncated = true;
                break;
            }
            if let Ok(application) = application_by_window(window) {
                applications.push(application);
            }
        }
        applications.sort_by(|a, b| {
            (&a.image_path, a.process_id, a.window_handle).cmp(&(
                &b.image_path,
                b.process_id,
                b.window_handle,
            ))
        });
        Ok((applications, windows.truncated))
    })
}

pub(crate) fn application_for_element(
    process_id: u32,
    image_path: &str,
    fingerprint: &str,
) -> Result<WindowsForegroundApplication, AgentError> {
    let image_path = image_path.to_owned();
    let fingerprint = fingerprint.to_owned();
    super::super::native_ui_identity::run(move || {
        let _com = ComGuard::initialize()?;
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|_| failure("Windows UI Automation is unavailable", false))?;
        Ok(resolve_element_window(&automation, process_id, &image_path, &fingerprint)?.application)
    })
}

/// Native child windows belong to their GA_ROOT, not to a popup's owner.
pub(super) fn element_window(
    element: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
) -> Result<isize, AgentError> {
    let deadline = Instant::now() + HARD_DEADLINE;
    let mut current = element.clone();
    for _ in 0..64 {
        if Instant::now() >= deadline {
            break;
        }
        let hwnd = unsafe { current.CurrentNativeWindowHandle() }
            .map_err(|_| failure("cannot identify the UI element window", false))?;
        if !hwnd.0.is_null() {
            let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
            if root.0.is_null() {
                return Err(failure("the selected UI window disappeared", false));
            }
            return Ok(root.0 as isize);
        }
        current = unsafe { walker.GetParentElement(&current) }
            .map_err(|_| failure("the selected UI element has no live window", false))?;
    }
    Err(failure(
        "the selected element window search exceeded its bounds",
        false,
    ))
}

pub(super) struct ElementWindow {
    pub(super) application: WindowsForegroundApplication,
    pub(super) native_root: IUIAutomationElement,
    pub(super) selected: RetainedUiaElement,
}

pub(super) fn resolve_element_window(
    automation: &IUIAutomation,
    process_id: u32,
    image_path: &str,
    fingerprint: &str,
) -> Result<ElementWindow, AgentError> {
    require_current_session(process_id)?;
    let started = process_start(process_id)
        .ok_or_else(|| failure("the selected UI process is unavailable", false))?;
    let selected = retained_identity(fingerprint, process_id, started)?;
    let walker = unsafe { automation.ControlViewWalker() }
        .map_err(|_| failure("cannot resolve the selected element window", false))?;
    let window_handle = element_window(&selected.element, &walker)?;
    if window_handle != selected.window_handle
        || runtime_key(&selected.element)? != selected.runtime_id
    {
        return Err(failure(
            "the selected UI element changed or moved to another window",
            false,
        ));
    }
    let native_root = unsafe { automation.ElementFromHandle(HWND(window_handle as *mut _)) }
        .map_err(|_| failure("selected native window disappeared", false))?;
    // Resolve the application and its logical root from the same host traversal.
    let mut root = native_root.clone();
    let application = window_application(window_handle, |_, host| {
        let (pid, logical) = current_hosted_root(&native_root, &walker, host)?;
        root = logical;
        Ok(pid)
    })?;
    if application.process_id != process_id
        || application.process_started_at != started
        || !path_eq(&application.image_path, image_path)
    {
        return Err(failure(
            "the selected UI element no longer belongs to its application",
            false,
        ));
    }
    if runtime_key(&root)? != selected.root_id {
        return Err(failure("the selected UI window root changed", false));
    }
    Ok(ElementWindow {
        application,
        native_root,
        selected,
    })
}

#[derive(Default)]
struct WindowEnumeration {
    handles: Vec<isize>,
    truncated: bool,
}

impl WindowEnumeration {
    fn push(&mut self, handle: isize) {
        if self.handles.len() < 4096 {
            self.handles.push(handle);
        } else {
            self.truncated = true;
        }
    }
}

unsafe extern "system" fn collect_window(hwnd: HWND, context: LPARAM) -> BOOL {
    // EnumWindows invokes this callback synchronously while the vector is alive.
    let windows = unsafe { &mut *(context.0 as *mut WindowEnumeration) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        windows.push(hwnd.0 as isize);
    }
    BOOL(1)
}

fn executable_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn current_hosted_root(
    root: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    host_process_id: u32,
) -> Result<(u32, IUIAutomationElement), AgentError> {
    hosted_root(
        root,
        walker,
        host_process_id,
        Instant::now() + HARD_DEADLINE,
        &mut 0,
        ACTION_MAX_NODES,
    )
}

pub(super) fn hosted_root(
    root: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    host_process_id: u32,
    deadline: Instant,
    visited: &mut usize,
    max_visits: usize,
) -> Result<(u32, IUIAutomationElement), AgentError> {
    let hwnd = unsafe { root.CurrentNativeWindowHandle() }.map_err(|_| hosted_incomplete())?;
    if hwnd.0.is_null() {
        return Err(hosted_incomplete());
    }
    unique_hosted_root(
        root.clone(),
        deadline,
        visited,
        max_visits,
        |node| {
            if !in_window(node, hwnd.0 as isize) {
                return Err(hosted_incomplete());
            }
            let pid = unsafe { node.CurrentProcessId() }.map_err(|_| hosted_incomplete())?;
            if pid <= 0 {
                return Err(hosted_incomplete());
            }
            if pid as u32 != host_process_id
                && unsafe { node.CurrentControlType() }.map_err(|_| hosted_incomplete())?
                    == UIA_WindowControlTypeId
            {
                return Ok(Some(pid as u32));
            }
            Ok(None)
        },
        |node, first| protection::adjacent(walker, node, first),
    )
}

fn hosted_incomplete() -> AgentError {
    failure(
        "cannot fully identify the hosted window's application root",
        false,
    )
}

// Descendants of a logical window are rendered content, not additional
// applications. Examine its siblings before accepting a unique root.
fn unique_hosted_root<T: Clone>(
    root: T,
    deadline: Instant,
    visited: &mut usize,
    max_visits: usize,
    mut candidate: impl FnMut(&T) -> Result<Option<u32>, AgentError>,
    mut adjacent: impl FnMut(&T, bool) -> windows::core::Result<Option<T>>,
) -> Result<(u32, T), AgentError> {
    let mut ancestors = Vec::new();
    let mut current = root;
    let mut found = None;
    loop {
        if *visited >= max_visits || Instant::now() >= deadline {
            return Err(hosted_incomplete());
        }
        *visited += 1;
        if let Some(pid) = candidate(&current)? {
            if found.replace((pid, current.clone())).is_some() {
                return Err(failure(
                    "the hosted window has multiple application roots",
                    false,
                ));
            }
        } else if let Some(child) = adjacent(&current, true).map_err(|_| hosted_incomplete())? {
            if ancestors.len() >= usize::from(ACTION_MAX_DEPTH) {
                return Err(hosted_incomplete());
            }
            ancestors.push(current);
            current = child;
            continue;
        }
        loop {
            if Instant::now() >= deadline {
                return Err(hosted_incomplete());
            }
            if ancestors.is_empty() {
                return found.ok_or_else(hosted_incomplete);
            }
            if let Some(next) = adjacent(&current, false).map_err(|_| hosted_incomplete())? {
                current = next;
                break;
            }
            current = ancestors.pop().expect("non-root element has a parent");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_reports_omitted_windows() {
        let mut enumeration = WindowEnumeration::default();
        for handle in 1..=4096 {
            enumeration.push(handle);
        }
        assert!(!enumeration.truncated);
        enumeration.push(4097);
        assert!(enumeration.truncated);
        assert_eq!(enumeration.handles.len(), 4096);
    }

    #[test]
    fn application_session_rejects_service_and_other_user_sessions() {
        assert!(validate_session(0, 0).is_err());
        assert!(validate_session(1, 0).is_err());
        assert!(validate_session(1, 2).is_err());
        assert!(validate_session(2, 2).is_ok());
    }

    #[test]
    fn missing_window_never_falls_back_to_foreground() {
        assert!(application_by_window(0).is_err());
    }

    #[test]
    fn hosted_lookup_stops_at_the_application_but_checks_other_branches() {
        let mut visited = 4;
        let found = unique_hosted_root(
            0,
            Instant::now() + HARD_DEADLINE,
            &mut visited,
            8,
            |node| Ok((*node == 2).then_some(73)),
            |node, first| match (*node, first) {
                (0, true) => Ok(Some(1)),
                (1, true) => Ok(Some(2)),
                (2, true) => panic!("nested renderer must not be inspected"),
                (1, false) => Ok(Some(3)),
                _ => Ok(None),
            },
        )
        .unwrap();
        assert_eq!(found, (73, 2));
        assert_eq!(visited, 8);
    }

    #[test]
    fn incomplete_or_ambiguous_hosted_tree_never_returns_a_partial_match() {
        for (limit, second) in [(2, Some(74)), (3, Some(73)), (3, Some(74)), (3, None)] {
            let mut visited = 0;
            let result = unique_hosted_root(
                0,
                Instant::now() + HARD_DEADLINE,
                &mut visited,
                limit,
                |node| {
                    Ok(match node {
                        1 => Some(73),
                        2 => second,
                        _ => None,
                    })
                },
                |node, first| match (*node, first) {
                    (0, true) => Ok(Some(1)),
                    (1, false) if second.is_none() => Err(windows::core::Error::from_hresult(
                        windows::Win32::Foundation::E_FAIL,
                    )),
                    (1, false) => Ok(Some(2)),
                    _ => Ok(None),
                },
            );
            assert!(result.is_err());
            assert!(visited <= limit);
        }
    }

    #[test]
    fn hosted_lookup_stops_at_the_depth_limit_and_deadline() {
        for deadline in [Instant::now(), Instant::now() + HARD_DEADLINE] {
            let mut visited = 0;
            let result = unique_hosted_root(
                0,
                deadline,
                &mut visited,
                ACTION_MAX_NODES,
                |_| Ok(None),
                |node, first| Ok(first.then_some(*node + 1)),
            );
            assert!(result.is_err());
            assert!(visited <= usize::from(ACTION_MAX_DEPTH) + 1);
        }
    }
}
