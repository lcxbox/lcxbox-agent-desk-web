//! Screenshot safety is independent of model-facing UI projection budgets.
use super::*;
use std::collections::HashSet;
use windows::Win32::Foundation::HWND;
use windows::core::Interface;

fn incomplete(detail: &'static str) -> AgentError {
    tracing::warn!(detail, "Windows screenshot safety scan incomplete");
    failure_with_kind(
        AgentErrorKind::SessionUnavailable,
        &format!(
            "screenshot safety check could not complete: {detail}; no protected content was confirmed and no screenshot was taken. Retry after the application responds."
        ),
        true,
    )
}

fn checked<T>(value: windows::core::Result<T>, field: &'static str) -> Result<T, AgentError> {
    value.map_err(|error| {
        tracing::warn!(
            field,
            hresult = error.code().0,
            "Windows screenshot safety property failed"
        );
        incomplete(field)
    })
}

// The generated wrapper converts S_OK + null (normal end of siblings) into an
// error. Inspect the native HRESULT and nullable output separately instead.
pub(super) fn adjacent(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    first: bool,
) -> windows::core::Result<Option<IUIAutomationElement>> {
    let mut raw = std::ptr::null_mut();
    let status = unsafe {
        let method = if first {
            walker.vtable().GetFirstChildElement
        } else {
            walker.vtable().GetNextSiblingElement
        };
        method(walker.as_raw(), element.as_raw(), &mut raw)
    };
    let value = (!raw.is_null()).then(|| unsafe { IUIAutomationElement::from_raw(raw) });
    status.ok()?;
    Ok(value)
}

// A provider can return an endless chain of anonymous children or siblings.
// Bound the number of such visits independently of the UI projection limits.
const MAX_ANONYMOUS_VISITS: usize = 65_536;

fn scan_graph<T, K: Eq + std::hash::Hash + Clone>(
    root: T,
    deadline: Instant,
    mut key: impl FnMut(&T) -> Result<Option<K>, AgentError>,
    mut protected: impl FnMut(&T) -> Result<bool, AgentError>,
    mut next: impl FnMut(&T, bool) -> Result<Option<T>, AgentError>,
) -> Result<bool, AgentError> {
    let check_time = || {
        if Instant::now() >= deadline {
            return Err(incomplete("UIA traversal timed out"));
        }
        Ok(())
    };
    let mut node = root;
    let mut parents = Vec::new();
    let mut siblings = HashSet::new();
    let mut visited = HashSet::new();
    let mut anonymous = 0;
    loop {
        check_time()?;
        let fresh = if let Some(id) = key(&node)? {
            if !siblings.insert(id.clone()) {
                return Err(incomplete("UIA sibling cycle"));
            }
            visited.insert(id)
        } else {
            anonymous += 1;
            if anonymous > MAX_ANONYMOUS_VISITS {
                return Err(incomplete("UIA anonymous traversal limit exceeded"));
            }
            true
        };
        if fresh {
            if protected(&node)? {
                return Ok(true);
            }
            // Offscreen and anonymous containers can have visible descendants.
            check_time()?;
            if let Some(child) = next(&node, true)? {
                parents.push((node, siblings));
                siblings = HashSet::new();
                node = child;
                continue;
            }
        }
        // Stream siblings one at a time and never follow a sibling of the root.
        loop {
            check_time()?;
            let Some(parent) = parents.pop() else {
                return Ok(false);
            };
            if let Some(sibling) = next(&node, false)? {
                parents.push(parent);
                node = sibling;
                break;
            }
            (node, siblings) = parent;
        }
    }
}

pub(super) fn scan(
    automation: &IUIAutomation,
    root: IUIAutomationElement,
    hwnd: HWND,
) -> Result<bool, AgentError> {
    let walker = checked(
        unsafe { automation.RawViewWalker() },
        "raw UIA tree unavailable",
    )?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(8);
    let mut nodes = 0usize;
    let result = scan_graph(
        root,
        deadline,
        |node| {
            if !in_window(node, hwnd.0 as isize) {
                return Err(incomplete("UIA window membership unavailable"));
            }
            runtime_id(node).map_err(|_| incomplete("UIA identity unavailable"))
        },
        |node| {
            nodes += 1;
            let offscreen = checked(
                unsafe { node.CurrentIsOffscreen() },
                "visibility unavailable",
            )?
            .as_bool();
            Ok(!offscreen
                && checked(
                    unsafe { node.CurrentIsPassword() },
                    "password marker unavailable",
                )?
                .as_bool())
        },
        |node, first| {
            checked(
                adjacent(&walker, node, first),
                if first {
                    "first child unavailable"
                } else {
                    "next sibling unavailable"
                },
            )
        },
    );
    tracing::debug!(nodes, elapsed_ms = started.elapsed().as_millis() as u64, completed = result.is_ok(), protected = ?result.as_ref().ok(), "Windows screenshot safety scan");
    result
}

pub(super) fn foreground(process_id: u32, image_path: &str) -> Result<bool, AgentError> {
    let image_path = image_path.to_owned();
    super::super::native_ui_identity::run(move || {
        let before = resolve_foreground_application()?;
        if before.process_id != process_id || !path_eq(&before.image_path, &image_path) {
            return Err(incomplete("foreground application changed"));
        }
        let _com = ComGuard::initialize()?;
        let automation: IUIAutomation = checked(
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) },
            "UIA unavailable",
        )?;
        let hwnd = HWND(before.window_handle as *mut _);
        let root = checked(
            unsafe { automation.ElementFromHandle(hwnd) },
            "foreground root unavailable",
        )?;
        let result = scan(&automation, root, hwnd)?;
        let after = resolve_foreground_application()?;
        if before.window_handle != after.window_handle
            || before.process_id != after.process_id
            || before.process_started_at != after.process_started_at
            || !path_eq(&before.image_path, &after.image_path)
        {
            return Err(incomplete("foreground application changed during scan"));
        }
        Ok(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    #[test]
    fn deep_large_trees_do_not_inherit_projection_limits() {
        let mut visits = 0;
        let result = scan_graph(
            0usize,
            deadline(),
            |n| Ok(Some(*n)),
            |_| {
                visits += 1;
                Ok(false)
            },
            |n, first| Ok(first.then(|| if *n < 4096 { n + 1 } else { 0 })),
        );
        assert!(!result.unwrap());
        assert_eq!(visits, 4097);
    }

    #[test]
    fn anonymous_siblings_are_checked_individually_without_prefetching() {
        let mut inspected = Vec::new();
        let protected = scan_graph(
            0,
            deadline(),
            |&n| Ok((n == 0).then_some(n)),
            |&n| {
                inspected.push(n);
                Ok(n == 2)
            },
            |&n, first| match (n, first) {
                (0, true) => Ok(Some(1)),
                (1, true) => Ok(None),
                (1, false) => Ok(Some(2)),
                _ => panic!("visited beyond a protected sibling"),
            },
        )
        .unwrap();
        assert!(protected);
        assert_eq!(inspected, [0, 1, 2]);
    }

    #[test]
    fn anonymous_container_preserves_descendants_and_following_siblings() {
        for password in [None, Some(2), Some(3)] {
            let mut inspected = Vec::new();
            let protected = scan_graph(
                0,
                deadline(),
                |&n| Ok((n != 1).then_some(n)),
                |&n| {
                    inspected.push(n);
                    Ok(password == Some(n))
                },
                |&n, first| match (n, first) {
                    (0, true) => Ok(Some(1)),
                    (1, true) => Ok(Some(2)),
                    (1, false) => Ok(Some(3)),
                    (0, false) => panic!("left the selected window"),
                    _ => Ok(None),
                },
            )
            .unwrap();
            assert_eq!(protected, password.is_some());
            assert_eq!(
                inspected,
                if password == Some(2) {
                    vec![0, 1, 2]
                } else {
                    vec![0, 1, 2, 3]
                }
            );
        }
    }

    #[test]
    fn repeated_sibling_identity_after_descending_rejects_capture() {
        let error = scan_graph(
            0,
            deadline(),
            |&n| Ok(Some(n)),
            |_| Ok(false),
            |&n, first| match (n, first) {
                (0, true) => Ok(Some(1)),
                (1, true) => Ok(Some(2)),
                (1, false) => Ok(Some(1)),
                _ => Ok(None),
            },
        )
        .unwrap_err();
        assert!(error.message.contains("sibling cycle"));
    }

    #[test]
    fn anonymous_child_and_sibling_cycles_are_bounded() {
        for child_cycle in [false, true] {
            let mut visits = 0;
            let error = scan_graph(
                0,
                Instant::now() + Duration::from_secs(8),
                |&n| Ok((n == 0).then_some(n)),
                |_| {
                    visits += 1;
                    Ok(false)
                },
                |&n, first| Ok((n == 0 || child_cycle == first).then_some(1)),
            )
            .unwrap_err();
            assert_eq!(visits, 1 + MAX_ANONYMOUS_VISITS);
            assert!(error.message.contains("anonymous traversal limit"));
        }
    }

    #[test]
    fn missing_identity_or_failed_enumeration_does_not_end_a_branch_normally() {
        for failure in ["identity", "child", "sibling"] {
            let error = scan_graph(
                0,
                deadline(),
                |&n| {
                    if n == 1 && failure == "identity" {
                        return Err(incomplete("identity"));
                    }
                    Ok((n == 0).then_some(n))
                },
                |_| Ok(false),
                |&n, first| match (n, first) {
                    (0, true) => Ok(Some(1)),
                    (1, true) if failure == "child" => Err(incomplete("child")),
                    (1, false) => Err(incomplete("sibling")),
                    _ => Ok(None),
                },
            )
            .unwrap_err();
            assert_eq!(error.kind, AgentErrorKind::SessionUnavailable);
            assert!(error.message.contains(failure));
        }
    }

    #[test]
    fn protected_and_incomplete_are_different_results() {
        assert!(
            scan_graph(
                0,
                deadline(),
                |n| Ok(Some(*n)),
                |_| Ok(true),
                |_, _| Ok(None)
            )
            .unwrap()
        );
        let error = scan_graph(
            0,
            deadline(),
            |n| Ok(Some(*n)),
            |_| Err(incomplete("password marker unavailable")),
            |_, _| Ok(None),
        )
        .unwrap_err();
        assert_eq!(error.kind, AgentErrorKind::SessionUnavailable);
        assert!(error.retryable);
        assert!(
            scan_graph(
                0,
                Instant::now(),
                |n| Ok(Some(*n)),
                |_| Ok(false),
                |_, _| Ok(None)
            )
            .is_err()
        );
    }
}
