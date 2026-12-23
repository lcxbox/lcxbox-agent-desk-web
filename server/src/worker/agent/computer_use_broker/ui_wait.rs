//! One bounded UI read, with no aliases issued for intermediate samples.
use super::super::{ensure_read_unexpired, native_ui_identity, run_blocking};
use super::*;
use crate::model::settings::SharedSettings;
use desk_agent_protocol::{
    ReadContextOutput,
    computer_use::{UiWait, UiWaitCondition, UiWaitReport, UiWaitStatus},
};

pub(super) fn record_sample(
    params: &UiInspectParams,
    usage: &mut UiWaitReport,
    tree: &CollectedUiTree,
) {
    usage.samples += 1;
    usage.visited_nodes += tree.visited;
    usage.read_bytes += tree.read_bytes;
    let state = evaluate(params.wait.as_ref().expect("wait branch"), tree);
    usage.status = if state == UiWaitStatus::TimedOut
        && (usage.visited_nodes >= params.max_nodes || usage.read_bytes >= params.max_bytes)
    {
        UiWaitStatus::Indeterminate
    } else {
        state
    };
}

fn evaluate(wait: &UiWait, tree: &CollectedUiTree) -> UiWaitStatus {
    use UiWaitStatus::*;
    if tree.truncated {
        return Indeterminate;
    }
    let state = match tree.nodes.as_slice() {
        [] if wait.condition == UiWaitCondition::Appeared => Some(false),
        [node] if !node.is_protected => match wait.condition {
            UiWaitCondition::Appeared => Some(true),
            UiWaitCondition::Enabled => {
                use desk_agent_protocol::computer_use::UiEnabledState::*;
                match node.enabled {
                    Enabled => Some(true),
                    Disabled => Some(false),
                    Unknown | Unsupported => None,
                }
            }
            UiWaitCondition::ToggleIs => node.toggle_state.map(|v| Some(v) == wait.desired),
        },
        _ => None,
    };
    match state {
        Some(true) => Matched,
        Some(false) => TimedOut,
        None => Indeterminate,
    }
}

impl ComputerUseBroker {
    pub(crate) async fn wait_for_ui(
        self: Arc<Self>,
        params: UiInspectParams,
        settings: Arc<SharedSettings>,
        expiry: Option<jiff::Timestamp>,
    ) -> Result<ReadContextOutput, AgentError> {
        params
            .validate_selection()
            .map_err(|message| error(AgentErrorKind::InvalidInput, message, false))?;
        let matcher = super::ui_matcher(&params)?;
        let start = StdInstant::now();
        let wait = params.wait.as_ref().expect("wait branch");
        let expiry = expiry.ok_or_else(|| {
            error(
                AgentErrorKind::PermissionDenied,
                "Waiting for UI requires an expiring exact read grant",
                false,
            )
        })?;
        ensure_read_unexpired(Some(expiry))?;
        let remaining = expiry
            .as_millisecond()
            .saturating_sub(jiff::Timestamp::now().as_millisecond())
            .max(0) as u64;
        let deadline = start + StdDuration::from_millis(remaining.min(u64::from(wait.timeout_ms)));
        let permit = Arc::new(self.ui_wait.clone().try_acquire_owned().map_err(|_| {
            error(
                AgentErrorKind::HostAtCapacity,
                "A UI wait is already running on this device",
                false,
            )
        })?);
        let mut report = UiWaitReport {
            status: UiWaitStatus::TimedOut,
            samples: 0,
            visited_nodes: 0,
            read_bytes: 0,
        };
        let generation = self.ui_identity_generation.load(Ordering::SeqCst);
        let worker = self.worker_generation.load(Ordering::SeqCst);
        let initial_policy = settings.read().await.computer_use.clone();
        ensure_observation_enabled(&initial_policy)?;
        let current = || {
            ensure_read_unexpired(Some(expiry))?;
            if self.ui_identity_generation.load(Ordering::SeqCst) != generation
                || self.worker_generation.load(Ordering::SeqCst) != worker
            {
                return Err(error(
                    AgentErrorKind::SessionUnavailable,
                    "The UI session changed during observation",
                    false,
                ));
            }
            Ok(())
        };
        while report.samples < 9 && StdInstant::now() < deadline {
            current()?;
            let broker = self.clone();
            let settings_for_sample = settings.clone();
            let matcher = matcher.clone();
            let request = params.clone();
            let held = permit.clone();
            let usage = report.clone();
            let ceiling = initial_policy.clone();
            let sample = run_blocking(move || {
                native_ui_identity::run_until(deadline, move || {
                    let _held = held;
                    ensure_read_unexpired(Some(expiry))?;
                    if settings_for_sample.blocking_read().computer_use != ceiling {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "The UI observation policy changed between samples",
                            false,
                        ));
                    }
                    let output = broker.inspect_ui_sample(
                        &request,
                        &ceiling,
                        Some(usage),
                        matcher,
                        None,
                        Default::default(),
                    )?;
                    if settings_for_sample.blocking_read().computer_use != ceiling {
                        return Err(error(
                            AgentErrorKind::PermissionDenied,
                            "The UI observation policy changed during sampling",
                            false,
                        ));
                    }
                    Ok(output)
                })
            });
            let result = tokio::time::timeout_at(deadline.into(), sample).await;
            current()?;
            if StdInstant::now() >= deadline {
                break;
            }
            let Ok(sample) = result else {
                break;
            };
            match sample?? {
                ReadContextOutput::DesktopUiWaitUnmatched(usage)
                    if usage.status == UiWaitStatus::TimedOut =>
                {
                    report = usage
                }
                output => return Ok(output),
            }
            let next = StdInstant::now() + StdDuration::from_millis(250);
            if report.samples == 9 {
                break;
            }
            tokio::time::sleep_until(deadline.min(next).into()).await;
        }
        current()?;
        if settings.read().await.computer_use != initial_policy {
            return Err(error(
                AgentErrorKind::PermissionDenied,
                "The UI observation policy changed during sampling",
                false,
            ));
        }
        Ok(ReadContextOutput::DesktopUiWaitUnmatched(report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control() -> CollectedUiNode {
        CollectedUiNode {
            ancestors: Vec::new(),
            location: Default::default(),
            window_fingerprint: None,
            is_collection: false,
            collapsed_children: 0,
            native_id: None,
            parent_index: None,
            role: "check box".into(),
            name: Some("on".into()),
            value: Some("true".into()),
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
            ancestor_path: vec![],
            fingerprint: "native".into(),
        }
    }

    #[test]
    fn wait_relies_on_complete_typed_native_state_only() {
        let mut tree = CollectedUiTree {
            application_state: None,
            focus_node: None,
            nodes: vec![control()],
            truncated: false,
            visited: 1,
            read_bytes: 27,
        };
        let mut wait = UiWait {
            condition: UiWaitCondition::ToggleIs,
            desired: Some(true),
            timeout_ms: 2000,
        };
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.nodes[0].toggle_state = Some(false);
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::TimedOut);
        tree.nodes[0].toggle_state = Some(true);
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Matched);
        tree.nodes[0].is_protected = true;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.nodes[0].is_protected = false;
        wait.condition = UiWaitCondition::Enabled;
        wait.desired = None;
        use desk_agent_protocol::computer_use::UiEnabledState::*;
        tree.nodes[0].enabled = Unsupported;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.nodes[0].enabled = Unknown;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.nodes[0].enabled = Enabled;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Matched);
        wait.condition = UiWaitCondition::Appeared;
        tree.truncated = true;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.truncated = false;
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Matched);
        tree.nodes.push(control());
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::Indeterminate);
        tree.nodes.clear();
        assert_eq!(evaluate(&wait, &tree), UiWaitStatus::TimedOut);
    }

    fn params() -> UiInspectParams {
        UiInspectParams {
            retirement_candidates: vec![],
            wait: Some(UiWait {
                condition: UiWaitCondition::Enabled,
                desired: None,
                timeout_ms: 500,
            }),
            element_only: true,
            root: None,
            scope: Default::default(),
            query: Some(desk_agent_protocol::computer_use::UiInspectQuery {
                element_id: Some("element".into()),
                query: None,
                regex: true,
                case_sensitive: false,
                roles: vec![],
            }),
            max_nodes: 10,
            max_depth: 2,
            max_bytes: 1024,
            allow_unfiltered: false,
            overview: true,
            focused_only: false,
        }
    }

    #[test]
    fn unmatched_samples_charge_native_visits_even_without_projected_nodes() {
        let mut params = params();
        params.wait.as_mut().unwrap().condition = UiWaitCondition::Appeared;
        for (visited, read_bytes) in [(5, 1), (1, 512)] {
            let mut usage = UiWaitReport {
                samples: 0,
                visited_nodes: 0,
                read_bytes: 0,
                status: UiWaitStatus::TimedOut,
            };
            let sample = CollectedUiTree {
                application_state: None,
                focus_node: None,
                nodes: Vec::new(),
                visited,
                read_bytes,
                truncated: false,
            };
            record_sample(&params, &mut usage, &sample);
            assert_eq!(usage.status, UiWaitStatus::TimedOut);
            record_sample(&params, &mut usage, &sample);
            assert_eq!(usage.status, UiWaitStatus::Indeterminate);
            assert_eq!(usage.samples, 2);
            assert_eq!(usage.visited_nodes, visited * 2);
            assert_eq!(usage.read_bytes, read_bytes * 2);
        }
    }

    #[tokio::test]
    async fn a_wait_blocks_only_the_second_wait_and_refuses_missing_expiry() {
        let broker = Arc::new(ComputerUseBroker::new());
        let settings = Arc::new(SharedSettings::from(Default::default()));
        let params = params();
        let _slot = broker.ui_wait.clone().try_acquire_owned().unwrap();
        let blocked = broker
            .clone()
            .wait_for_ui(
                params.clone(),
                settings.clone(),
                Some(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5)),
            )
            .await
            .unwrap_err();
        assert_eq!(blocked.kind, AgentErrorKind::HostAtCapacity);
        assert_eq!(
            broker
                .wait_for_ui(params, settings, None)
                .await
                .unwrap_err()
                .kind,
            AgentErrorKind::PermissionDenied
        );
    }
}
