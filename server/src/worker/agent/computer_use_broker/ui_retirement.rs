//! Match only explicitly granted objects. The native thread owns the window
//! bindings. Its optional checks must never displace sampled nodes.
use super::*;
use desk_agent_protocol::computer_use::UiRetirementTarget;

struct Probe {
    target: UiRetirementTarget,
    pid: u32,
    started: u64,
    window: Option<String>,
}

const RETIREMENT_PROBE_BUDGET_MS: i64 = 75;

impl ComputerUseBroker {
    // The application catalog prunes disappeared scoped objects. Resolve old
    // tokens first, but do no native work until the sample actually succeeds.
    pub(super) fn prepare_retirements(
        &self,
        params: &UiInspectParams,
        ceiling: &ComputerUseSettings,
        session: &str,
        grant: Option<(jiff::Timestamp, &SharedSettings)>,
    ) -> impl FnOnce(&mut UiInspectOutput) {
        self.prepare_retirements_with_budget(
            params,
            ceiling,
            session,
            grant,
            RETIREMENT_PROBE_BUDGET_MS,
        )
    }

    fn prepare_retirements_with_budget(
        &self,
        params: &UiInspectParams,
        ceiling: &ComputerUseSettings,
        session: &str,
        grant: Option<(jiff::Timestamp, &SharedSettings)>,
        max_budget_ms: i64,
    ) -> impl FnOnce(&mut UiInspectOutput) {
        let batch = grant.and_then(|(expiry, settings)| {
            if params.retirement_candidates.is_empty() {
                return None;
            }
            let snapshot = self.identity_snapshot();
            let incarnation = format!("{session}:{}", self.current_incarnation_nonce());
            let objects = self.objects.lock().ok()?;
            let probes: Vec<_> = params
                .retirement_candidates
                .iter()
                .filter_map(|target| bind(&objects, &snapshot, &incarnation, ceiling, target))
                .collect();
            (!probes.is_empty()).then_some((expiry, settings, snapshot, probes))
        });
        move |output| {
            let Some((expiry, settings, snapshot, probes)) = batch else {
                return;
            };
            let policy_current = || {
                settings
                    .try_read()
                    .is_ok_and(|s| &s.computer_use == ceiling)
            };
            if self.identity_snapshot() != snapshot
                || output.nodes.len() >= params.max_nodes as usize
                || !policy_current()
            {
                return;
            }
            let now = StdInstant::now();
            let remaining = expiry
                .as_millisecond()
                .saturating_sub(jiff::Timestamp::now().as_millisecond());
            if remaining <= 10 {
                return;
            }
            let deadline =
                now + StdDuration::from_millis((remaining - 10).min(max_budget_ms) as u64);
            let result = super::super::native_ui_identity::run_until(deadline, move || {
                Ok(confirmed(
                    probes,
                    deadline,
                    ui_platform::process_matches,
                    ui_platform::window_closed,
                ))
            });
            if let Ok(targets) = result
                && !targets.is_empty()
                && StdInstant::now() < deadline
                && self.identity_snapshot() == snapshot
                && policy_current()
            {
                append_within_limits(output, params, targets);
            }
        }
    }
}

fn bind(
    objects: &HashMap<String, StoredObject>,
    snapshot: &str,
    incarnation: &str,
    ceiling: &ComputerUseSettings,
    target: &UiRetirementTarget,
) -> Option<Probe> {
    let resolve = |token: &str| {
        objects
            .get(&reference_storage_key(token, snapshot))
            .filter(|entry| entry.incarnation == incarnation)
            .map(|entry| &entry.resolved)
    };
    let ResolvedObject::Application {
        process_id,
        process_started_at: Some(started),
        image_path,
        scoped_window_id,
        ..
    } = resolve(&target.application)?
    else {
        return None;
    };
    if !(1..=i32::MAX as u32).contains(process_id)
        || *started == 0
        || !ceiling.application_allowed(image_path)
    {
        return None;
    }
    let window = if let Some(token) = &target.window {
        let ResolvedObject::Window {
            process_id: pid,
            scoped_window_id: scope,
            image_path: path,
            fingerprint,
        } = resolve(token)?
        else {
            return None;
        };
        if pid != process_id || scope != scoped_window_id || !path_eq(path, image_path) {
            return None;
        }
        Some(fingerprint.clone())
    } else {
        None
    };
    Some(Probe {
        target: target.clone(),
        pid: *process_id,
        started: *started,
        window,
    })
}

fn confirmed(
    probes: Vec<Probe>,
    deadline: StdInstant,
    mut process_matches: impl FnMut(u32, u64) -> Option<bool>,
    mut window_closed: impl FnMut(u32, u64, &str) -> bool,
) -> Vec<UiRetirementTarget> {
    let mut states = HashMap::new();
    let mut targets = Vec::new();
    for Probe {
        target,
        pid,
        started,
        window,
    } in probes
    {
        if StdInstant::now() >= deadline {
            break;
        }
        let live = *states
            .entry((pid, started))
            .or_insert_with(|| process_matches(pid, started));
        let ended = match (live, window) {
            (Some(false), None) => true,
            (Some(true), Some(id)) => {
                StdInstant::now() < deadline && window_closed(pid, started, &id)
            }
            _ => false,
        };
        if ended && !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

fn append_within_limits(
    output: &mut UiInspectOutput,
    params: &UiInspectParams,
    targets: Vec<UiRetirementTarget>,
) {
    let slots = (params.max_nodes as usize).saturating_sub(output.nodes.len());
    let Ok(used) = inspect_output_serialized_len(output) else {
        return;
    };
    let mut remaining = ui_result_limit(params)
        .saturating_sub(used)
        .saturating_sub(r#","retirements":[]"#.len());
    for target in targets.into_iter().take(slots) {
        let Ok(encoded) = serde_json::to_vec(&target) else {
            break;
        };
        let bytes = encoded.len() + usize::from(!output.retirements.is_empty());
        if bytes > remaining {
            break;
        }
        output.retirements.push(target);
        remaining -= bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(app: &str, window: Option<&str>) -> UiRetirementTarget {
        UiRetirementTarget {
            application: app.into(),
            window: window.map(str::to_owned),
        }
    }

    fn params() -> UiInspectParams {
        UiInspectParams {
            retirement_candidates: vec![],
            wait: None,
            allow_unfiltered: true,
            overview: false,
            query: None,
            element_only: false,
            scope: Default::default(),
            focused_only: false,
            root: None,
            max_depth: 1,
            max_nodes: 4,
            max_bytes: 8192,
        }
    }

    fn output() -> UiInspectOutput {
        UiInspectOutput {
            retirements: vec![],
            application_token: None,
            wait: None,
            adapter: ComputerUseAdapterRef {
                kind: ui_platform::adapter().0,
                version: "1".into(),
            },
            nodes: vec![],
            application_state: None,
            focus_node: None,
            context_ancestors: Vec::new(),
            context_edges: Vec::new(),
            owner_selectable_windows: vec![],
            truncated: true,
        }
    }

    #[test]
    fn only_the_bound_window_can_be_probed() {
        let broker = ComputerUseBroker::new();
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let app = broker.issue_ref_for_tests(
            ObjectKind::Application,
            ResolvedObject::Application {
                process_id: 42,
                process_started_at: Some(37),
                scoped_window_id: None,
                window_handle: 0,
                image_path: path.clone(),
            },
        );
        let window = |pid| {
            broker
                .issue_ref_for_tests(
                    ObjectKind::Window,
                    ResolvedObject::Window {
                        process_id: pid,
                        scoped_window_id: None,
                        image_path: path.clone(),
                        fingerprint: "native".into(),
                    },
                )
                .token
        };
        let target = candidate(&app.token, Some(&window(42)));
        let other = candidate(&app.token, Some(&window(41)));
        let ceiling = ComputerUseSettings::default();
        let denied = ComputerUseSettings {
            allowed_application_paths: vec![format!("{path}.other")],
            ..ceiling.clone()
        };
        let objects = broker.objects.lock().unwrap();
        let check = |token: &UiRetirementTarget, settings: &ComputerUseSettings, session: &str| {
            bind(&objects, &app.snapshot_id, session, settings, token)
        };
        let bound = check(&target, &ceiling, "test-incarnation").unwrap();
        assert_eq!((bound.pid, bound.started), (42, 37));
        assert_eq!(bound.window.as_deref(), Some("native"));
        assert!(check(&other, &ceiling, "test-incarnation").is_none());
        assert!(check(&target, &denied, "test-incarnation").is_none());
        assert!(check(&target, &ceiling, "another-desktop").is_none());
        assert!(
            bind(
                &objects,
                "unknown-generation",
                "test-incarnation",
                &ceiling,
                &target
            )
            .is_none()
        );
    }

    #[test]
    fn explicit_endings_only_with_one_check_per_process() {
        let probe = |app, pid, window: Option<&str>| Probe {
            target: candidate(app, window),
            pid,
            started: 1,
            window: window.map(str::to_owned),
        };
        let mut calls = 0;
        let targets = confirmed(
            vec![
                probe("a", 1, None),
                probe("a", 1, Some("closed")),
                probe("a", 1, Some("alive")),
                probe("b", 2, None),
                probe("b", 2, Some("old")),
                probe("b2", 2, None),
                probe("c", 3, None),
                probe("c", 3, Some("unknown")),
            ],
            StdInstant::now() + StdDuration::from_secs(2),
            |pid, _| {
                calls += 1;
                match pid {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                }
            },
            |pid, _, id| {
                assert_eq!(pid, 1);
                id == "closed"
            },
        );
        assert_eq!(calls, 3);
        assert_eq!(
            targets,
            vec![
                candidate("a", Some("closed")),
                candidate("b", None),
                candidate("b2", None)
            ]
        );
        assert!(
            confirmed(
                vec![probe("a", 1, None)],
                StdInstant::now(),
                |_, _| panic!(),
                |_, _, _| panic!()
            )
            .is_empty()
        );
    }

    #[test]
    fn original_sample_wins_over_extra_items_and_bytes() {
        let mut limits = params();
        let sample = output();
        let targets = vec![candidate("a", None), candidate("b", Some("w"))];
        let mut one = sample.clone();
        limits.max_nodes = 1;
        append_within_limits(&mut one, &limits, targets.clone());
        assert_eq!(one.retirements, &targets[..1]);
        limits.max_nodes = 2;
        limits.max_bytes = inspect_output_serialized_len(&one).unwrap() as u32;
        let mut exact = sample.clone();
        append_within_limits(&mut exact, &limits, targets.clone());
        assert_eq!(exact, one);
        limits.max_bytes -= 1;
        let mut short = sample.clone();
        append_within_limits(&mut short, &limits, targets);
        assert_eq!(short, sample);
    }

    #[test]
    fn retirements_share_the_full_typed_ui_budget() {
        let mut sample = output();
        let mut limits = params();
        limits.max_bytes = desk_diagnose_core::conversation_attachment::MAX_UI_JSON_BYTES as u32;
        let object_ref = ObjectRef {
            token: "app".into(),
            snapshot_id: "desk".into(),
            object_kind: ObjectKind::Application,
        };
        let node = UiNodeProjection {
            location: Default::default(),
            application_state: None,
            collapsed_children: 0,
            ancestor_path: Vec::new(),
            native_id: None,
            object_ref,
            parent_index: None,
            role: "application".into(),
            name: Some("x".repeat(440)),
            value: None,
            is_protected: false,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            toggle_state: None,
            range: None,
            expansion: None,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            supported_actions: vec![],
        };
        let typed = |output: &UiInspectOutput| {
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(output.clone()))
        };
        let fits = |output: &UiInspectOutput| {
            desk_diagnose_core::conversation_attachment::source::validate_output(&typed(output))
                .is_ok()
        };
        while fits(&sample) {
            sample.nodes.push(node.clone());
        }
        sample.nodes.pop();
        limits.max_nodes = sample.nodes.len() as u32 + 16;
        let targets = (0..16)
            .map(|i| candidate(&format!("app-{i:064}"), None))
            .collect::<Vec<_>>();
        let mut over = sample.clone();
        over.retirements = targets.clone();
        assert!(!fits(&over));
        assert!(inspect_output_serialized_len(&over).unwrap() > limits.max_bytes as usize);
        let mut result = sample.clone();
        append_within_limits(&mut result, &limits, targets);
        assert!(fits(&result));
        assert_eq!(result.nodes, sample.nodes);
        assert_eq!(result.truncated, sample.truncated);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_process_exit_is_distinct_from_a_live_instance() {
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let started =
            crate::worker::agent::macos_accessibility_observer::process_start(pid).unwrap();
        let live = ui_platform::process_matches(pid, started);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert_eq!(live, Some(true));
        assert_eq!(ui_platform::process_matches(pid, started), Some(false));
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    #[test]
    fn device_checks_the_original_start_time_and_ignores_expired_grants() {
        assert_eq!(RETIREMENT_PROBE_BUDGET_MS, 75);
        crate::worker::agent::native_ui_identity::run(|| Ok(())).unwrap();
        let broker = ComputerUseBroker::new();
        let session = "desktop";
        let incarnation = format!("{session}:{}", broker.current_incarnation_nonce());
        let pid = std::process::id();
        let path = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let app = broker
            .issue_ref(
                "s",
                &incarnation,
                ObjectKind::Application,
                ResolvedObject::Application {
                    process_id: pid,
                    process_started_at: Some(u64::MAX),
                    image_path: path,
                    scoped_window_id: Some(53),
                    window_handle: 0,
                },
            )
            .unwrap();
        let mut request = params();
        request
            .retirement_candidates
            .push(candidate(&app.token, None));
        let mut sample = output();
        let settings = SharedSettings::from(Default::default());
        let ceiling = settings.blocking_read().computer_use.clone();
        broker.prepare_retirements_with_budget(
            &request,
            &ceiling,
            session,
            Some((jiff::Timestamp::UNIX_EPOCH, &settings)),
            2_000,
        )(&mut sample);
        assert!(sample.retirements.is_empty());
        let expiry = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5);
        let grant = Some((expiry, &settings));
        settings.blocking_write().computer_use.enabled = !ceiling.enabled;
        broker.prepare_retirements_with_budget(&request, &ceiling, session, grant, 2_000)(
            &mut sample,
        );
        assert!(sample.retirements.is_empty());
        settings.blocking_write().computer_use.enabled = ceiling.enabled;
        let finish =
            broker.prepare_retirements_with_budget(&request, &ceiling, session, grant, 2_000);
        broker.prune_disappeared_scoped_windows(&Default::default());
        assert!(broker.resolve_ref(&app).is_err());
        finish(&mut sample);
        assert_eq!(sample.retirements, request.retirement_candidates);
    }
}
