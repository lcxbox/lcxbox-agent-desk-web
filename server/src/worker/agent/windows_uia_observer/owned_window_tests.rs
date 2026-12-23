//! Interactive tests create and destroy only their own native windows.
use super::*;
use std::sync::mpsc;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

mod cross_process;

struct Fixture {
    windows: [isize; 2],
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fixture {
    fn start() -> Self {
        Self::with_password(false)
    }

    fn with_password(password: bool) -> Self {
        Self::with_controls(password, false)
    }

    fn with_controls(password: bool, scroll: bool) -> Self {
        Self::start_controls(password, scroll, false)
    }

    fn start_controls(password: bool, scroll: bool, compound: bool) -> Self {
        let (stop, stopped) = mpsc::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let mut handles = Vec::new();
            for (index, title) in [w!("Parity fixture alpha"), w!("Parity fixture beta")]
                .into_iter()
                .enumerate()
            {
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        title,
                        WS_OVERLAPPEDWINDOW,
                        40 + index as i32 * 40,
                        40,
                        240 + index as i32 * 40,
                        160,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .expect("create fixture window");
                if compound && index == 0 {
                    add_numeric_and_expansion_controls(hwnd);
                }
                if scroll && index == 0 {
                    unsafe {
                        let list = CreateWindowExW(
                            Default::default(),
                            w!("LISTBOX"),
                            w!("Parity scroll list"),
                            WS_CHILD
                                | WS_VISIBLE
                                | WS_VSCROLL
                                | WINDOW_STYLE(LBS_NOINTEGRALHEIGHT as u32),
                            10,
                            10,
                            180,
                            80,
                            Some(hwnd),
                            None,
                            None,
                            None,
                        )
                        .expect("create scroll fixture");
                        for row in 0..80 {
                            let text =
                                windows::core::HSTRING::from(format!("Fixture row {row:02}"));
                            SendMessageW(
                                list,
                                LB_ADDSTRING,
                                None,
                                Some(windows::Win32::Foundation::LPARAM(text.as_ptr() as isize)),
                            );
                        }
                    }
                }
                if scroll && index == 1 {
                    unsafe {
                        CreateWindowExW(
                            Default::default(),
                            w!("EDIT"),
                            w!("Fixture readback field"),
                            WS_CHILD | WS_VISIBLE,
                            10,
                            10,
                            180,
                            25,
                            Some(hwnd),
                            None,
                            None,
                            None,
                        )
                    }
                    .expect("create value readback fixture control");
                    unsafe {
                        CreateWindowExW(
                            Default::default(),
                            w!("BUTTON"),
                            w!("Fixture toggle"),
                            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                            10,
                            40,
                            180,
                            25,
                            Some(hwnd),
                            None,
                            None,
                            None,
                        )
                    }
                    .expect("create toggle fixture control");
                }
                if password && index == 1 {
                    unsafe {
                        CreateWindowExW(
                            Default::default(),
                            w!("EDIT"),
                            w!("test secret"),
                            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_PASSWORD as u32),
                            10,
                            10,
                            120,
                            25,
                            Some(hwnd),
                            None,
                            None,
                            None,
                        )
                    }
                    .expect("create password fixture control");
                }
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                handles.push(hwnd);
            }
            ready
                .send([handles[0].0 as isize, handles[1].0 as isize])
                .unwrap();
            while stopped.try_recv().is_err() {
                let mut message = MSG::default();
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                // UIA uses synchronous window messages. Wake for them immediately.
                unsafe { MsgWaitForMultipleObjectsEx(None, 10, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
            }
            for hwnd in handles {
                unsafe {
                    DestroyWindow(hwnd).unwrap();
                }
            }
        });
        let windows = started
            .recv_timeout(Duration::from_secs(5))
            .expect("fixture started");
        Self {
            windows,
            stop,
            thread: Some(thread),
        }
    }
}

fn add_numeric_and_expansion_controls(parent: windows::Win32::Foundation::HWND) {
    #[link(name = "comctl32")]
    unsafe extern "system" {
        fn InitCommonControls();
    }
    unsafe {
        InitCommonControls();
        CreateWindowExW(
            Default::default(),
            w!("msctls_trackbar32"),
            w!("Fixture range"),
            WS_CHILD | WS_VISIBLE,
            8,
            8,
            180,
            34,
            Some(parent),
            Some(HMENU(4241 as _)),
            None,
            None,
        )
        .expect("create numeric fixture");
        let combo = CreateWindowExW(
            Default::default(),
            w!("COMBOBOX"),
            w!("Fixture combo"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
            8,
            52,
            180,
            90,
            Some(parent),
            Some(HMENU(4242 as _)),
            None,
            None,
        )
        .expect("create expandable fixture");
        for label in [w!("Today"), w!("Tomorrow")] {
            SendMessageW(
                combo,
                CB_ADDSTRING,
                None,
                Some(windows::Win32::Foundation::LPARAM(label.as_ptr() as isize)),
            );
        }
    }
}

#[test]
#[ignore = "creates and manipulates only disposable trackbar and combo box controls"]
fn owned_numeric_and_expansion_controls_verify_native_state() {
    use desk_agent_protocol::computer_use::{UiExpansionState, UiInspectParams};
    let _fixture = Fixture::start_controls(false, false, true);
    let native = application_by_process(std::process::id()).unwrap();
    let selected = super::super::computer_use_broker::ObservedApplication {
        window_handle: native.window_handle,
        scoped_window_id: None,
        window_title: None,
        process_id: native.process_id,
        image_path: native.image_path.clone(),
        process_started_at: Some(native.process_started_at),
    };
    let observe = || {
        collect_application_selection(
            &selected,
            &UiInspectParams {
                retirement_candidates: vec![],
                wait: None,
                root: None,
                scope: UiInspectScope::All,
                allow_unfiltered: true,
                query: None,
                overview: false,
                focused_only: false,
                element_only: false,
                max_depth: 16,
                max_nodes: 300,
                max_bytes: 262144,
            },
            None,
            None,
            Default::default(),
        )
        .unwrap()
    };
    let tree = observe();
    // The title bar's system menu can also advertise ExpandCollapse.
    let find = |id: &str, kind| {
        tree.nodes
            .iter()
            .find(|n| n.native_id.as_deref() == Some(id) && n.supported_actions.contains(&kind))
            .unwrap_or_else(|| panic!("missing {kind:?} on fixture {id}"))
    };
    let slider = find("4241", UiSemanticActionKind::SetRangeValue);
    let combo = find("4242", UiSemanticActionKind::SetExpanded);
    assert!(
        !slider
            .supported_actions
            .contains(&UiSemanticActionKind::SetValue)
    );
    let initial = slider.range.unwrap();
    assert_eq!(combo.expansion, Some(UiExpansionState::Collapsed));
    let apply = |node: &CollectedUiNode, action| {
        apply_action(
            native.process_id,
            &native.image_path,
            &node.fingerprint,
            &action,
            &mut ReadbackBudget::fixture(),
        )
    };
    for invalid in [
        UiSemanticAction::SetRangeValue {
            value: initial.maximum + 1.0,
        },
        UiSemanticAction::SetValue { value: "12".into() },
    ] {
        assert!(matches!(apply(slider, invalid), Err((_, false))));
    }
    assert_eq!(
        observe()
            .nodes
            .iter()
            .find(|n| n.fingerprint == slider.fingerprint)
            .unwrap()
            .range,
        Some(initial)
    );
    let target = if initial.value == initial.minimum {
        initial.maximum
    } else {
        initial.minimum
    };
    assert_eq!(
        apply(slider, UiSemanticAction::SetRangeValue { value: target })
            .unwrap()
            .check,
        Some(UiCheckState::Matched)
    );
    assert_eq!(
        observe()
            .nodes
            .iter()
            .find(|n| n.fingerprint == slider.fingerprint)
            .unwrap()
            .range
            .unwrap()
            .value,
        target
    );
    for (desired, check) in [
        (true, UiCheckState::Matched),
        (true, UiCheckState::AlreadySatisfied),
        (false, UiCheckState::Matched),
        (false, UiCheckState::AlreadySatisfied),
    ] {
        assert_eq!(
            apply(combo, UiSemanticAction::SetExpanded { desired })
                .unwrap()
                .check,
            Some(check)
        );
    }
    assert_eq!(
        observe()
            .nodes
            .iter()
            .find(|n| n.fingerprint == combo.fingerprint)
            .unwrap()
            .expansion,
        Some(UiExpansionState::Collapsed)
    );
}

#[test]
#[ignore = "operates only on disposable controls through the production UIA adapter"]
fn owned_window_semantic_scroll_moves_only_the_selected_control() {
    use desk_agent_protocol::computer_use::UiInspectParams;
    use windows::Win32::UI::Accessibility::{IUIAutomationScrollPattern, UIA_ScrollPatternId};
    let foreground = unsafe { GetForegroundWindow() };
    let fixture = Fixture::with_controls(false, true);
    let native = application_by_process(std::process::id()).unwrap();
    let selected = super::super::computer_use_broker::ObservedApplication {
        window_handle: native.window_handle,
        scoped_window_id: None,
        window_title: None,
        process_id: native.process_id,
        image_path: native.image_path.clone(),
        process_started_at: Some(native.process_started_at),
    };
    let params = UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        root: None,
        scope: UiInspectScope::All,
        allow_unfiltered: true,
        query: None,
        overview: false,
        focused_only: false,
        element_only: false,
        max_depth: 16,
        max_nodes: 300,
        max_bytes: 262144,
    };
    let tree =
        collect_application_selection(&selected, &params, None, None, Default::default()).unwrap();
    let field = tree
        .nodes
        .iter()
        .find(|node| {
            node.value.as_deref() == Some("Fixture readback field")
                && node
                    .supported_actions
                    .contains(&UiSemanticActionKind::SetValue)
        })
        .expect("observed editable fixture control");
    let mut budget = ReadbackBudget::fixture();
    let toggle = tree
        .nodes
        .iter()
        .find(|node| node.name.as_deref() == Some("Fixture toggle"))
        .unwrap();
    for expected in [UiCheckState::Matched, UiCheckState::AlreadySatisfied] {
        let result = apply_action(
            native.process_id,
            &native.image_path,
            &toggle.fingerprint,
            &UiSemanticAction::Toggle { desired: true },
            &mut budget,
        )
        .unwrap();
        assert_eq!(result.check, Some(expected));
    }
    let row = tree
        .nodes
        .iter()
        .find(|node| node.name.as_deref() == Some("Fixture row 01"))
        .unwrap();
    let selected_row = apply_action(
        native.process_id,
        &native.image_path,
        &row.fingerprint,
        &UiSemanticAction::Select,
        &mut budget,
    )
    .unwrap();
    assert_eq!(selected_row.check, Some(UiCheckState::Matched));
    for value in [" 样例😀 ", ""] {
        let action = UiSemanticAction::SetValue {
            value: value.into(),
        };
        let result = apply_action(
            native.process_id,
            &native.image_path,
            &field.fingerprint,
            &action,
            &mut budget,
        )
        .unwrap();
        assert_eq!(result.check, Some(UiCheckState::Matched));
    }
    // Withdraw authority as soon as the write is visible, before verifying it.
    let field_id = field.fingerprint.clone();
    let observed = field_id.clone();
    let path = native.image_path.clone();
    let started = native.process_started_at;
    let failed_readback = super::super::native_ui_identity::run_guarded(
        move || {
            Ok(apply_action(
                std::process::id(),
                &path,
                &field_id,
                &UiSemanticAction::SetValue {
                    value: "changed".into(),
                },
                &mut ReadbackBudget::fixture(),
            ))
        },
        move || {
            let element = retained_element(&observed, std::process::id(), started)?;
            let pattern = value_pattern(&element)?;
            if value_matches(
                &unsafe { pattern.CurrentValue() }.unwrap(),
                &BSTR::from("changed"),
            ) {
                return Err(action_failure("fixture lease withdrawn"));
            }
            Ok(())
        },
    )
    .unwrap();
    let Err((error, may_have_effect)) = failed_readback else {
        panic!("readback must stop when the fixture lease is withdrawn");
    };
    assert!(may_have_effect);
    assert!(!error.retryable);
    assert!(error.message.contains("verification was interrupted"));
    assert!(error.message.contains("Do not replay"));
    let target = tree
        .nodes
        .iter()
        .find(|node| {
            node.supported_actions
                .contains(&UiSemanticActionKind::Scroll)
        })
        .expect("observed scrollable listbox")
        .fingerprint
        .clone();
    let read = || {
        let target = target.clone();
        super::super::native_ui_identity::run(move || {
            let element = retained_element(&target, std::process::id(), native.process_started_at)?;
            let pattern: IUIAutomationScrollPattern =
                unsafe { element.GetCurrentPatternAs(UIA_ScrollPatternId) }.unwrap();
            Ok(unsafe { pattern.CurrentVerticalScrollPercent() }.unwrap())
        })
        .unwrap()
    };
    let before = read();
    assert!(
        preflight_action(
            native.process_id,
            &native.image_path,
            &target,
            &UiSemanticAction::Scroll {
                horizontal: 1,
                vertical: 0
            }
        )
        .is_err()
    );
    assert_eq!(before, read());
    assert!(matches!(
        apply_action(
            native.process_id,
            &native.image_path,
            &target,
            &UiSemanticAction::Scroll {
                horizontal: 1,
                vertical: 0
            },
            &mut budget,
        ),
        Err((_, false))
    ));
    assert_eq!(before, read());
    let action = UiSemanticAction::Scroll {
        horizontal: 0,
        vertical: 2,
    };
    preflight_action(native.process_id, &native.image_path, &target, &action).unwrap();
    apply_action(
        native.process_id,
        &native.image_path,
        &target,
        &action,
        &mut ReadbackBudget::fixture(),
    )
    .unwrap();
    assert!(read() > before, "fresh scroll position must move down");
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);
    drop(fixture);
    assert!(matches!(
        apply_action(
            native.process_id,
            &native.image_path,
            &target,
            &action,
            &mut ReadbackBudget::fixture()
        ),
        Err((_, false))
    ));
}

#[test]
#[ignore = "uses only disposable windows through the production broker and PNG collector"]
fn owned_window_broker_returns_png_for_the_selected_reference() {
    broker_capture(false);
}

#[test]
#[ignore = "creates a disposable password control and verifies capture rejection"]
fn owned_window_broker_rejects_protected_controls() {
    broker_capture(true);
}

fn broker_capture(password: bool) {
    use super::super::computer_use_broker::ComputerUseBroker;
    use crate::model::settings::ComputerUseSettings;
    use desk_agent_protocol::ScreenCaptureParams;
    use desk_agent_protocol::computer_use::{DesktopSessionInspectParams, UiInspectParams};
    use std::sync::Arc;
    let fixture = Fixture::with_password(password);
    let application = application_by_process(std::process::id()).unwrap();
    let ceiling = ComputerUseSettings {
        enabled: true,
        observe: true,
        allowed_application_paths: vec![application.image_path],
        ..Default::default()
    };
    let broker = Arc::new(ComputerUseBroker::new());
    let session = broker
        .inspect_desktop_session(
            &DesktopSessionInspectParams {
                include_active_application: false,
            },
            &ceiling,
        )
        .unwrap();
    let mut params = UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        root: Some(session.session),
        scope: Default::default(),
        allow_unfiltered: true,
        query: None,
        overview: false,
        focused_only: false,
        element_only: false,
        max_depth: 16,
        max_nodes: 300,
        max_bytes: 262144,
    };
    let catalog = broker.inspect_desktop_ui(&params, &ceiling).unwrap();
    assert_eq!(catalog.nodes.len(), 1);
    params.root = Some(catalog.nodes[0].object_ref.clone());
    broker.note_external_input();
    let tree = broker.inspect_desktop_ui(&params, &ceiling).unwrap();
    let window = tree
        .owner_selectable_windows
        .iter()
        .find(|window| window.title.as_deref() == Some("Parity fixture beta"))
        .expect("selected beta window")
        .object_ref
        .clone();
    let capture = ScreenCaptureParams {
        window: Some(window.clone()),
        display: None,
    };
    if password {
        assert!(matches!(
            broker.acquire_screen_capture_permit(&capture, "fixture-display"),
            Err(AgentError {
                kind: AgentErrorKind::PermissionDenied,
                message, ..
            }) if message.contains("visible protected UI control")
        ));
        return;
    }
    let permit = broker
        .acquire_screen_capture_permit(&capture, "fixture-display")
        .unwrap();
    let output = super::super::collectors::screen_capture::collect(
        &capture,
        &Default::default(),
        permit.window_target(),
    )
    .unwrap();
    permit.validate_window_after_capture().unwrap();
    assert_eq!(output.window, Some(window));
    assert_eq!(&output.image[..8], b"\x89PNG\r\n\x1a\n");
    assert!(output.width > 240 && output.width <= 280);
    assert!(output.window_geometry.is_some());
    drop(fixture);
    assert!(permit.validate_window_after_capture().is_err());
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
#[ignore = "creates two disposable windows on an interactive Windows desktop"]
fn owned_windows_are_read_together_and_selected_independently() {
    exercise_owned_windows(false);
}

#[test]
#[ignore = "captures only a disposable fixture window using WGC"]
fn owned_window_capture_uses_selected_window_and_rejects_closed_target() {
    exercise_owned_windows(true);
}

fn exercise_owned_windows(capture: bool) {
    let fixture = Fixture::start();
    let native = application_by_process(std::process::id()).unwrap();
    let application = super::super::computer_use_broker::ObservedApplication {
        window_handle: 0,
        scoped_window_id: None,
        window_title: None,
        process_id: native.process_id,
        image_path: native.image_path.clone(),
        process_started_at: Some(native.process_started_at),
    };
    let params = desk_agent_protocol::computer_use::UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        root: None,
        scope: Default::default(),
        allow_unfiltered: true,
        query: None,
        overview: false,
        focused_only: false,
        element_only: false,
        max_depth: 8,
        max_nodes: 128,
        max_bytes: 128 * 1024,
    };
    let tree = collect_application_selection(&application, &params, None, None, Default::default())
        .unwrap();
    let alpha = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("Parity fixture alpha"))
        .expect("first window");
    let beta = tree
        .nodes
        .iter()
        .find(|n| n.name.as_deref() == Some("Parity fixture beta"))
        .expect("second window");
    assert_ne!(alpha.fingerprint, beta.fingerprint);
    assert_eq!(
        alpha.window_fingerprint.as_deref(),
        Some(alpha.fingerprint.as_str())
    );
    assert_eq!(
        beta.window_fingerprint.as_deref(),
        Some(beta.fingerprint.as_str())
    );
    let beta_id = beta.fingerprint.clone();
    let target = application_for_element(native.process_id, &native.image_path, &beta_id).unwrap();
    let selected = super::super::computer_use_broker::ObservedApplication {
        window_handle: target.window_handle,
        scoped_window_id: None,
        window_title: None,
        process_id: target.process_id,
        image_path: target.image_path,
        process_started_at: Some(target.process_started_at),
    };
    let tree =
        collect_application_selection(&selected, &params, Some(&beta_id), None, Default::default())
            .unwrap();
    assert!(
        tree.nodes
            .iter()
            .any(|n| n.name.as_deref() == Some("Parity fixture beta"))
    );
    assert!(
        !tree
            .nodes
            .iter()
            .any(|n| n.name.as_deref() == Some("Parity fixture alpha"))
    );
    let closed = || {
        let id = beta_id.clone();
        super::super::native_ui_identity::run(move || {
            Ok(window_closed(
                native.process_id,
                native.process_started_at,
                &id,
            ))
        })
        .unwrap()
    };
    assert!(!closed());
    if capture {
        use desk_capture_engine::image_capture::windows_window_capture::{
            WindowsWindowCaptureTarget, capture_independent_window,
        };
        use desk_capture_engine::model::image_capture::ImageInfo;
        let target = WindowsWindowCaptureTarget {
            window_handle: selected.window_handle,
            host_process_id: native.process_id,
            host_process_started_at: native.process_started_at,
        };
        let frame = capture_independent_window(&target).expect("capture selected fixture window");
        assert!(frame.get_width() > 240 && frame.get_width() <= 280);
        assert!(frame.get_height() > 100 && frame.get_height() <= 160);
        assert_eq!(
            frame.get_data().len(),
            (frame.get_width() * frame.get_height() * 4) as usize
        );
        unsafe {
            let _ = ShowWindow(
                windows::Win32::Foundation::HWND(selected.window_handle as *mut _),
                SW_SHOWMINNOACTIVE,
            );
        }
        assert!(capture_independent_window(&target).is_err());
        assert!(!closed());
        drop(fixture);
        assert!(capture_independent_window(&target).is_err());
    } else {
        drop(fixture);
    }
    assert!(closed());
    assert!(application_for_element(native.process_id, &native.image_path, &beta_id).is_err());
}

#[test]
#[ignore = "inspects only disposable controls through the production UIA adapter"]
fn owned_window_exact_inspection_proves_the_selected_subtree_without_visiting_siblings() {
    use desk_agent_protocol::computer_use::{UiInspectParams, UiInspectQuery};
    let fixture = Fixture::with_controls(false, true);
    let native = application_by_process(std::process::id()).unwrap();
    let mut app = super::super::computer_use_broker::ObservedApplication {
        window_handle: 0,
        scoped_window_id: None,
        window_title: None,
        process_id: native.process_id,
        image_path: native.image_path,
        process_started_at: Some(native.process_started_at),
    };
    let mut params = UiInspectParams {
        retirement_candidates: vec![],
        wait: None,
        root: None,
        scope: UiInspectScope::Content,
        allow_unfiltered: true,
        query: None,
        overview: false,
        focused_only: false,
        element_only: false,
        max_depth: 16,
        max_nodes: 300,
        max_bytes: 262144,
    };
    let tree =
        collect_application_selection(&app, &params, None, None, Default::default()).unwrap();
    let named = |name: &str| {
        tree.nodes
            .iter()
            .find(|n| n.name.as_deref() == Some(name))
            .unwrap()
            .fingerprint
            .clone()
    };
    let first = named("Parity fixture alpha");
    let second = named("Parity fixture beta");
    let row = named("Fixture row 01");
    let sibling = named("Fixture row 02");
    params.element_only = true;
    params.max_nodes = 1;
    params.query = Some(UiInspectQuery {
        element_id: Some(row.clone()),
        query: None,
        regex: true,
        case_sensitive: false,
        roles: vec![],
    });
    let inspect = |app: &_, params: &_, selection: Option<&str>| {
        collect_application_selection(app, params, selection, None, Default::default())
    };
    let exact = inspect(&app, &params, None).unwrap();
    assert_eq!(exact.visited, 1);
    assert_eq!(exact.nodes.len(), 1);
    assert_eq!(exact.nodes[0].fingerprint, row);
    app.window_handle = fixture.windows[0];
    let exact = inspect(&app, &params, Some(&first)).unwrap();
    assert_eq!(exact.visited, 1);
    assert_eq!(exact.nodes.len(), 1);
    assert_eq!(exact.nodes[0].fingerprint, row);
    assert!(!exact.truncated);
    assert!(inspect(&app, &params, Some(&sibling)).is_err());
    params.element_only = false;
    let filtered = inspect(&app, &params, Some(&first)).unwrap();
    assert_eq!(filtered.visited, 1);
    assert_eq!(filtered.nodes[0].fingerprint, row);
    assert!(inspect(&app, &params, Some(&sibling)).is_err());
    params.element_only = true;
    params.max_depth = 1;
    assert!(inspect(&app, &params, Some(&first)).is_err());
    params.max_depth = 16;
    params.scope = UiInspectScope::Menus;
    assert!(
        inspect(&app, &params, Some(&first))
            .unwrap()
            .nodes
            .is_empty()
    );
    params.scope = UiInspectScope::Content;
    params
        .query
        .as_mut()
        .unwrap()
        .roles
        .push("missing-role".into());
    assert!(
        inspect(&app, &params, Some(&first))
            .unwrap()
            .nodes
            .is_empty()
    );
    params.query.as_mut().unwrap().roles.clear();
    app.window_handle = fixture.windows[1];
    assert!(inspect(&app, &params, Some(&second)).is_err());
}
