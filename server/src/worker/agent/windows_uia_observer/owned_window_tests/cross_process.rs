//! A single renderer embeds native controls in two windows owned by the test host.
use super::*;
use crate::worker::agent::{computer_use_broker::ObservedApplication, native_ui_identity};
use desk_agent_protocol::computer_use::{UiInspectParams, UiInspectQuery};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows::core::PCWSTR;

const HOST: &str = "LCXBOX_TEST_UIA_HOST_WINDOWS";
const MOVE_FIELD: u32 = WM_APP + 1;
const STOP_RENDERER: u32 = WM_APP + 2;
const FIELD: i32 = 101;
const OTHER: i32 = 102;
const PASSWORD: i32 = 103;

fn owner(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn edit(parent: HWND, id: i32, top: i32, text: PCWSTR) -> HWND {
    let style = if id == PASSWORD { ES_PASSWORD } else { 0 };
    unsafe {
        CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            text,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style as u32),
            8,
            top,
            175,
            24,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
    }
    .unwrap()
}

#[test]
#[ignore = "helper for the isolated cross-process test"]
fn renderer_process() {
    let Ok(host) = std::env::var(HOST) else {
        return;
    };
    let (pid, [a, b]): (u32, [isize; 2]) = serde_json::from_str(&host).unwrap();
    let [alpha, beta] = [a, b].map(|h| HWND(h as *mut _));
    assert_eq!(
        process_image(pid).unwrap(),
        process_image(std::process::id()).unwrap()
    );
    for (hwnd, title) in [
        (alpha, "Parity fixture alpha"),
        (beta, "Parity fixture beta"),
    ] {
        assert_eq!(owner(hwnd), pid);
        let mut buf = [0; 64];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
        assert_eq!(String::from_utf16_lossy(&buf[..n]), title);
    }
    let field = edit(alpha, FIELD, 8, w!("alpha field"));
    let list = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("LISTBOX"),
            w!("Renderer list"),
            WS_CHILD | WS_VISIBLE,
            8,
            42,
            175,
            65,
            Some(alpha),
            None,
            None,
            None,
        )
    }
    .unwrap();
    for label in [w!("Renderer item 1"), w!("Renderer item 2")] {
        unsafe {
            SendMessageW(
                list,
                LB_ADDSTRING,
                None,
                Some(LPARAM(label.as_ptr() as isize)),
            );
        }
    }
    edit(beta, OTHER, 40, w!("beta field"));
    edit(beta, PASSWORD, 72, w!("fixture password"));
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline && owner(alpha) == pid && owner(beta) == pid {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.hwnd == field && msg.message == STOP_RENDERER {
                return;
            } else if msg.hwnd == field && msg.message == MOVE_FIELD {
                assert_eq!(unsafe { SetParent(field, Some(beta)) }.unwrap(), alpha);
            } else {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Renderer(Child);

impl Renderer {
    fn start(fixture: &Fixture) -> Self {
        let name = format!(
            "{}::renderer_process",
            module_path!().split_once("::").unwrap().1
        );
        let host = serde_json::to_string(&(std::process::id(), fixture.windows)).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &name, "--test-threads=1"])
            .env(HOST, host)
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
            .unwrap();
        Self(child)
    }

    fn wait_control(&mut self, window: HWND, id: i32) -> HWND {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(hwnd) = unsafe { GetDlgItem(Some(window), id) } {
                assert_eq!(owner(hwnd), self.0.id());
                assert_eq!(unsafe { GetAncestor(hwnd, GA_ROOT) }, window);
                return hwnd;
            }
            assert!(self.0.try_wait().unwrap().is_none(), "renderer exited");
            assert!(Instant::now() < deadline, "missing renderer control {id}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn shutdown(mut self, field: HWND) {
        assert_eq!(owner(field), self.0.id());
        unsafe { PostMessageW(Some(field), STOP_RENDERER, WPARAM(0), LPARAM(0)) }.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "renderer exited with {status}");
                assert!(!unsafe { IsWindow(Some(field)) }.as_bool());
                return;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        panic!("renderer did not exit");
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn inspect(
    app: &ObservedApplication,
    root: Option<&str>,
    focused: bool,
) -> Result<CollectedUiTree, AgentError> {
    let params = UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        root: None,
        scope: UiInspectScope::All,
        allow_unfiltered: true,
        query: root.filter(|_| !focused).map(|id| UiInspectQuery {
            element_id: Some(id.into()),
            query: None,
            regex: false,
            case_sensitive: false,
            roles: vec![],
        }),
        overview: false,
        focused_only: focused,
        element_only: !focused && root.is_some(),
        max_depth: 8,
        max_nodes: 128,
        max_bytes: 128 * 1024,
    };
    collect_application_selection(app, &params, root, None, Default::default())
}

fn write(
    app: &ObservedApplication,
    id: &str,
    text: &str,
) -> Result<AppliedUiAction, (AgentError, bool)> {
    apply_action(
        app.process_id,
        &app.image_path,
        id,
        &UiSemanticAction::SetValue { value: text.into() },
        &mut ReadbackBudget::fixture(),
    )
}

fn text(window: HWND, id: i32) -> String {
    // Cross-process caption lookups can retain the original CreateWindowExW text.
    // Ask the edit control itself for its current buffer independently of UIA.
    let edit = unsafe { GetDlgItem(Some(window), id) }.unwrap();
    let mut buf = [0u16; 64];
    let mut n = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            edit,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            2_000,
            Some(&mut n),
        )
    };
    assert_ne!(sent.0, 0, "WM_GETTEXT failed on control {id}");
    String::from_utf16(&buf[..n]).unwrap()
}

#[test]
#[ignore = "creates disposable host windows and a separate Win32 control renderer"]
fn owned_window_embedded_controls_stay_bound_to_the_original_window() {
    let fixture = Fixture::start();
    let [alpha, beta] = fixture.windows.map(|h| HWND(h as *mut _));
    let mut renderer = Renderer::start(&fixture);
    renderer.wait_control(beta, PASSWORD);
    let field = renderer.wait_control(alpha, FIELD);
    renderer.wait_control(beta, OTHER);
    let pid = std::process::id();
    let renderer_pid = renderer.0.id();
    assert_ne!(pid, renderer_pid);
    let host = application_by_process(pid).unwrap();
    let app = |window: HWND| ObservedApplication {
        window_handle: window.0 as isize,
        scoped_window_id: None,
        window_title: None,
        process_id: pid,
        image_path: host.image_path.clone(),
        process_started_at: Some(host.process_started_at),
    };
    let first = app(alpha);
    let second = app(beta);
    let a = inspect(&first, None, false).unwrap();
    let b = inspect(&second, None, false).unwrap();
    let field_id = a
        .nodes
        .iter()
        .find(|n| n.value.as_deref() == Some("alpha field"))
        .expect("embedded edit in first window")
        .fingerprint
        .clone();
    assert!(
        a.nodes
            .iter()
            .all(|n| n.value.as_deref() != Some("beta field"))
    );
    assert!(
        b.nodes
            .iter()
            .any(|n| n.value.as_deref() == Some("beta field"))
    );
    assert!(b.nodes.iter().all(|n| n.fingerprint != field_id));
    let row = a
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("Renderer item 2"))
        .expect("embedded list item");
    let retained = field_id.clone();
    let row_id = row.fingerprint.clone();
    native_ui_identity::run(move || {
        for (id, has_hwnd) in [(retained, true), (row_id, false)] {
            let element = retained_element(&id, pid, host.process_started_at)?;
            assert_eq!(
                unsafe { element.CurrentProcessId() }.unwrap() as u32,
                renderer_pid
            );
            assert_eq!(
                !unsafe { element.CurrentNativeWindowHandle() }
                    .unwrap()
                    .0
                    .is_null(),
                has_hwnd
            );
        }
        Ok(())
    })
    .unwrap();
    let exact = inspect(&first, Some(&field_id), false).unwrap();
    assert_eq!(exact.nodes.len(), 1);
    assert_eq!(exact.nodes[0].fingerprint, field_id);
    assert!(inspect(&second, Some(&field_id), false).is_err());
    assert!(inspect(&second, None, true).unwrap().nodes.is_empty());
    preflight_action(pid, &first.image_path, &field_id, &UiSemanticAction::Focus).unwrap();
    assert_eq!(
        write(&first, &field_id, "updated").unwrap().check,
        Some(UiCheckState::Matched)
    );
    assert_eq!(text(alpha, FIELD), "updated");
    assert_eq!(text(beta, OTHER), "beta field");
    let selected = apply_action(
        pid,
        &first.image_path,
        &row.fingerprint,
        &UiSemanticAction::Select,
        &mut ReadbackBudget::fixture(),
    )
    .unwrap();
    assert_eq!(selected.check, Some(UiCheckState::Matched));
    let capture = |tree: &CollectedUiTree| {
        let root = tree
            .nodes
            .iter()
            .find_map(|n| n.window_fingerprint.as_deref())
            .unwrap();
        resolve_window_capture_target(pid, &host.image_path, root)
    };
    assert_eq!(capture(&a).unwrap().window_handle, first.window_handle);
    assert!(resolve_window_capture_target(pid, &host.image_path, &field_id).is_err());
    assert!(matches!(
        capture(&b),
        Err(AgentError {
            kind: AgentErrorKind::PermissionDenied,
            ..
        })
    ));
    unsafe {
        let _ = EnableWindow(alpha, false);
        assert!(!IsWindowEnabled(alpha).as_bool());
    }
    assert!(matches!(
        write(&first, &field_id, "blocked"),
        Err((_, false))
    ));
    assert_eq!(text(alpha, FIELD), "updated");
    unsafe {
        let _ = EnableWindow(alpha, true);
        assert!(IsWindowEnabled(alpha).as_bool());
        PostMessageW(Some(field), MOVE_FIELD, WPARAM(0), LPARAM(0)).unwrap();
    }
    assert_eq!(renderer.wait_control(beta, FIELD), field);
    assert!(application_for_element(pid, &host.image_path, &field_id).is_err());
    assert!(inspect(&first, Some(&field_id), false).is_err());
    assert!(matches!(write(&first, &field_id, "stale"), Err((_, false))));
    assert_eq!(text(beta, FIELD), "updated");
    assert_eq!(text(beta, OTHER), "beta field");
    let moved = inspect(&second, None, false).unwrap();
    let fresh = moved
        .nodes
        .iter()
        .find(|n| n.value.as_deref() == Some("updated"))
        .unwrap();
    assert_ne!(fresh.fingerprint, field_id);
    assert_eq!(
        write(&second, &fresh.fingerprint, "new scope")
            .unwrap()
            .check,
        Some(UiCheckState::Matched)
    );
    assert_eq!(text(beta, FIELD), "new scope");
    renderer.shutdown(field);
    assert!(matches!(
        write(&second, &fresh.fingerprint, "closed"),
        Err((_, false))
    ));
}
