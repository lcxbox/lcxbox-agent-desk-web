//! Sequential native dispatch with a compact first-failure receipt.
use desk_agent_protocol::AgentError;
use desk_agent_protocol::computer_use::{
    ComputerActionKind, ComputerActionResultClass, ComputerActionStep,
};
use serde_json::json;

pub(crate) fn supports(steps: &[ComputerActionStep]) -> bool {
    !steps.is_empty()
        && steps.iter().all(|step| {
            matches!(
                step.action,
                ComputerActionKind::UiInApplication { .. }
                    | ComputerActionKind::BackgroundInput { .. }
            )
        })
}

/// `completed_steps` excludes the failed step, which may still have been dispatched.
fn recovery_progress(completed: usize, failed_step_may_have_effect: bool) -> &'static str {
    match (completed, failed_step_may_have_effect) {
        (0, false) => "No step was dispatched.",
        (0, true) => "The first step may have been dispatched; later steps were not executed.",
        (_, false) => "Earlier steps completed native dispatch; later steps were not executed.",
        (_, true) => {
            "Earlier steps completed native dispatch and the failed step may also have been dispatched; later steps were not executed."
        }
    }
}

pub(crate) fn rejected(step: usize, error: &AgentError) -> String {
    json!({
        "status":"stopped_on_error", "phase":"preflight", "failed_step_number":step,
        "completed_steps":0,"effect":"no_effect",
        "error":{"kind":error.kind,"code":error.error_code,"message":error.message},
        "recovery":"No steps were executed. Inspect the rejected control and correct the batch before replanning."
    }).to_string()
}

pub(crate) fn toggle_receipt(submitted: bool, native_readback: Option<bool>) -> serde_json::Value {
    json!({
        "already_satisfied":!submitted,
        "submitted":submitted,
        "native_readback":native_readback.is_some(),
        "state_confirmed":!submitted || native_readback == Some(true)
    })
}

pub(crate) fn execute(
    steps: &[ComputerActionStep],
    mut action: impl FnMut(&ComputerActionStep) -> Result<Option<serde_json::Value>, (AgentError, bool)>,
) -> (ComputerActionResultClass, String) {
    let mut last_scroll = None;
    let mut toggle = None;
    for (index, step) in steps.iter().enumerate() {
        let result = action(step);
        if let Ok(Some(receipt)) = &result {
            if matches!(
                step.action,
                ComputerActionKind::UiInApplication {
                    action: desk_agent_protocol::computer_use::UiSemanticAction::Toggle { .. },
                    ..
                }
            ) {
                if steps.len() == 1 {
                    toggle = Some(receipt.clone());
                }
            } else {
                last_scroll = Some(receipt.clone());
            }
        }
        if let Err((error, may_have_effect)) = result {
            tracing::warn!(step_number=index+1,total_steps=steps.len(),error_kind=?error.kind,may_have_effect,"application batch stopped at step");
            let class = if may_have_effect {
                ComputerActionResultClass::OutcomeUnknown
            } else if index == 0 {
                ComputerActionResultClass::DefinitelyNotStarted
            } else {
                ComputerActionResultClass::PartiallyApplied
            };
            return (class, json!({
                "status":"stopped_on_error", "phase":"execution", "failed_step_number":index+1,
                "completed_steps":index,
                "effect":if may_have_effect {"may_have_effect"} else {"no_effect"},
                "error":{"kind":error.kind,"code":error.error_code,"message":error.message},
                "recovery":format!("{} {}",recovery_progress(index,may_have_effect),"Read the current UI/window screenshot before replanning unfinished work. Do not replay the whole batch. Other authorized writes remain available; no user acknowledgement is required.")
            }).to_string());
        }
    }
    let mut receipt = json!({"status":"completed","execution_status":"dispatch_completed","verification_status":"unverified","completed_steps":steps.len(),"next":"Read the target UI/window screenshot and compare identifiable content before claiming success. If unchanged, reconsider the target position before increasing scroll distance."});
    if let Some(toggle) = toggle {
        receipt["next"] = json!(if toggle["already_satisfied"] == true {
            "The toggle already had the requested state. No toggle operation was submitted."
        } else if toggle["state_confirmed"] == true {
            "Native read-back confirmed the toggle state only. This does not verify the entire task."
        } else {
            "Toggle submitted. Its final state is unverified. Check the same control before claiming success. Do not replay the write."
        });
        receipt["toggle"] = toggle;
    } else if last_scroll.is_none() {
        receipt["next"] = json!(
            "Native dispatch completed. Inspect the target UI before claiming application success."
        );
    }
    if let Some(scroll) = last_scroll {
        receipt["last_scroll"] = scroll;
    }
    (
        ComputerActionResultClass::ChangedButUnverified,
        receipt.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::{AgentErrorKind, computer_use::*};
    fn steps() -> Vec<ComputerActionStep> {
        let app = ObjectRef {
            token: "app".into(),
            snapshot_id: "native".into(),
            object_kind: ObjectKind::Application,
            expires_at: "".into(),
        };
        (0..3)
            .map(|n| ComputerActionStep {
                target: ObjectRef {
                    token: format!("control-{n}"),
                    object_kind: ObjectKind::UiElement,
                    ..app.clone()
                },
                action: ComputerActionKind::UiInApplication {
                    application: app.clone(),
                    action: UiSemanticAction::Invoke,
                },
                before_summary: "observed".into(),
                after_intent: "invoke".into(),
                verification: "read later".into(),
            })
            .collect()
    }
    #[test]
    fn preflight_and_execution_stop_at_different_boundaries() {
        let error = || AgentError {
            kind: AgentErrorKind::InvalidInput,
            message: "not supported".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        };
        let mut ordinal = 0;
        let (class, execution) = execute(&steps(), |_| {
            ordinal += 1;
            if ordinal == 3 {
                Err((error(), false))
            } else {
                Ok(None)
            }
        });
        for (message, result, expected) in [
            (
                rejected(3, &error()),
                ComputerActionResultClass::DefinitelyNotStarted,
                0,
            ),
            (execution, class, 2),
        ] {
            let completed = ComputerActionCompleted {
                work_id: "work".into(),
                action_request_id: "call".into(),
                execution_generation: "attempt".into(),
                result,
                facts: vec![],
                output: None,
                message: Some(message),
            };
            let seen = desk_diagnose_core::application_batch::completion_receipt_reported(
                &completed,
                Some(3),
            )
            .unwrap()
            .observation
            .unwrap();
            assert_eq!(seen.failed_step, Some(3));
            assert_eq!(seen.completed_steps, Some(expected));
        }
    }
    #[test]
    fn toggle_reports_submission_and_real_readback_separately() {
        let mut steps = steps();
        let ComputerActionKind::UiInApplication { action, .. } = &mut steps[0].action else {
            unreachable!()
        };
        *action = UiSemanticAction::Toggle { desired: true };
        for (submitted, readback) in [
            (false, None),
            (true, None),
            (true, Some(true)),
            (true, Some(false)),
        ] {
            let (class, message) = execute(&steps[..1], |_| {
                Ok(Some(toggle_receipt(submitted, readback)))
            });
            let value: serde_json::Value = serde_json::from_str(&message).unwrap();
            assert_eq!(class, ComputerActionResultClass::ChangedButUnverified);
            assert_eq!(value["toggle"]["submitted"], submitted);
            assert_eq!(value["toggle"]["native_readback"], readback.is_some());
            assert_eq!(
                value["toggle"]["state_confirmed"],
                !submitted || readback == Some(true)
            );
            assert!(value.get("last_scroll").is_none());
        }
    }

    #[test]
    fn only_last_dispatched_scroll_is_returned_without_step_history() {
        let mut index = 0;
        let (_, message) = execute(&steps(), |_| {
            index += 1;
            Ok(if index < 3 {
                Some(
                    json!({"position":{"x":index * 100,"y":300},"horizontal_pixels":0,"vertical_pixels":-400}),
                )
            } else {
                None
            })
        });
        let value: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(value["last_scroll"]["position"]["x"], 200);
        assert_eq!(value["completed_steps"], 3);
        assert_eq!(value["execution_status"], "dispatch_completed");
        assert_eq!(value["verification_status"], "unverified");
        assert!(value.get("application_state_verified").is_none());
        assert!(value.get("steps").is_none());
    }
    #[test]
    fn successful_batch_has_only_count_and_no_steps() {
        let mut calls = 0;
        let (class, message) = execute(&steps(), |_| {
            calls += 1;
            Ok(None)
        });
        let value: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(calls, 3);
        assert_eq!(value["completed_steps"], 3);
        assert_eq!(value["execution_status"], "dispatch_completed");
        assert_eq!(value["verification_status"], "unverified");
        assert!(value.get("steps").is_none());
        let completed = ComputerActionCompleted {
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            result: class,
            facts: vec![],
            output: None,
            message: Some(message.clone()),
        };
        assert_eq!(
            desk_diagnose_core::application_batch::completion_receipt(&completed, Some(3)).unwrap(),
            Some((false, message))
        );
    }
    #[test]
    fn first_failure_stops_remaining_steps_without_replay() {
        for may_have_effect in [false, true] {
            let mut calls = 0;
            let (class, message) = execute(&steps(), |_| {
                calls += 1;
                if calls == 2 {
                    Err((
                        AgentError {
                            kind: AgentErrorKind::TargetOffline,
                            message: "window closed".into(),
                            retryable: true,
                            safe_for_model: true,
                            error_code: None,
                        },
                        may_have_effect,
                    ))
                } else {
                    Ok(None)
                }
            });
            let value: serde_json::Value = serde_json::from_str(&message).unwrap();
            assert_eq!(calls, 2);
            assert_eq!(
                class,
                if may_have_effect {
                    ComputerActionResultClass::OutcomeUnknown
                } else {
                    ComputerActionResultClass::PartiallyApplied
                }
            );
            assert_eq!(value["completed_steps"], 1);
            assert_eq!(value["failed_step_number"], 2);
            assert_eq!(value["error"]["message"], "window closed");
            assert!(value.get("steps").is_none());
        }
    }

    #[test]
    fn recovery_text_matches_what_was_dispatched() {
        assert_eq!(recovery_progress(0, false), "No step was dispatched.");
        assert!(recovery_progress(0, true).starts_with("The first step may have been"));
        assert!(!recovery_progress(0, true).contains("Earlier steps"));
        assert!(recovery_progress(2, false).starts_with("Earlier steps completed"));
        assert!(recovery_progress(2, true).contains("failed step may also"));
    }

    #[test]
    fn first_step_rejection_has_no_completed_dispatches() {
        let (class, message) = execute(&steps(), |_| {
            Err((
                AgentError {
                    kind: AgentErrorKind::Cancelled,
                    message: "lease revoked".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                },
                false,
            ))
        });
        assert_eq!(class, ComputerActionResultClass::DefinitelyNotStarted);
        let value: serde_json::Value = serde_json::from_str(&message).unwrap();
        assert_eq!(value["completed_steps"], 0);
    }

    #[test]
    fn native_failures_are_accepted_by_the_shared_center_projection() {
        let steps = steps();
        for failed_step in 1..=steps.len() {
            for may_have_effect in [false, true] {
                let mut calls = 0;
                let (class, message) = execute(&steps, |_| {
                    calls += 1;
                    if calls == failed_step {
                        Err((
                            AgentError {
                                kind: AgentErrorKind::Cancelled,
                                message: "native dispatch stopped".into(),
                                retryable: false,
                                safe_for_model: true,
                                error_code: None,
                            },
                            may_have_effect,
                        ))
                    } else {
                        Ok(None)
                    }
                });
                let completed = ComputerActionCompleted {
                    work_id: "work".into(),
                    action_request_id: "action".into(),
                    execution_generation: "generation".into(),
                    result: class,
                    facts: vec![],
                    output: None,
                    message: Some(message.clone()),
                };
                let (failed, receipt) = desk_diagnose_core::application_batch::completion_receipt(
                    &completed,
                    Some(steps.len()),
                )
                .unwrap()
                .unwrap();
                assert!(failed);
                assert_eq!(calls, failed_step);
                assert_eq!(receipt, message);
            }
        }
    }
}
