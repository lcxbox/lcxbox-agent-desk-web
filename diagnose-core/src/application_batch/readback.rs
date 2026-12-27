//! Only action-bound, value-free observations cross the device boundary.
use super::*;
use desk_agent_protocol::AgentErrorKind;
use desk_agent_protocol::computer_use::{
    ComputerActionCompleted, ComputerActionResultClass as Class, UiSemanticAction,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiCheckState {
    Matched,
    AlreadySatisfied,
    Mismatched,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiCheck {
    pub step: usize,
    pub state: UiCheckState,
}

pub fn requires_ui_check(action: &UiSemanticAction) -> bool {
    matches!(
        action,
        UiSemanticAction::SetValue { .. }
            | UiSemanticAction::SetRangeValue { .. }
            | UiSemanticAction::SetExpanded { .. }
            | UiSemanticAction::Toggle { .. }
            | UiSemanticAction::Focus
            | UiSemanticAction::Select
    )
}

impl UiCheck {
    pub fn stops_batch(self, total: usize) -> bool {
        self.state == UiCheckState::Mismatched
            || (self.state == UiCheckState::Unavailable && self.step < total)
    }
    pub fn stop_message(self, total: usize) -> String {
        let reason = if self.state == UiCheckState::Mismatched {
            "The observed state differed."
        } else {
            "The state could not be confirmed."
        };
        let tail = if self.step < total {
            " Later steps were not run."
        } else {
            ""
        };
        format!("Step {} was submitted. {reason}{tail}", self.step)
    }
}

/// Used only for projecting an already authenticated UI receipt.
pub fn ui_checks(content: &str) -> Option<Vec<UiCheck>> {
    #[derive(Deserialize)]
    struct Checks {
        checks: Vec<UiCheck>,
    }
    serde_json::from_str::<Checks>(content)
        .ok()
        .map(|v| v.checks)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    message: String,
    kind: Option<AgentErrorKind>,
    code: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "status", rename_all = "snake_case")]
enum UiReceipt {
    Completed {
        execution_status: String,
        verification_status: String,
        completed_steps: usize,
        checks: Vec<UiCheck>,
    },
    StoppedOnError {
        phase: String,
        completed_steps: usize,
        failed_step_number: usize,
        effect: String,
        checks: Vec<UiCheck>,
        error: Failure,
    },
}

fn invalid_receipt() -> AgentError {
    invalid("receipt", "invalid native UI action receipt")
}

/// Validate step identities at ingress. Preserve exact receipt bytes for durable replay.
pub fn completion_for_actions(
    completed: &ComputerActionCompleted,
    actions: &[ComputerActionStep],
) -> Result<ReportedBatchReceipt, AgentError> {
    let max = max_steps_for_actions(actions).ok_or_else(invalid_receipt)?;
    let message = completed.message.as_deref().unwrap_or_default();
    if max == MAX_BACKGROUND_STEPS {
        if let Ok(body) = serde_json::from_str::<Value>(message)
            && (body.get("checks").is_some() || body["phase"] == "verification")
        {
            return Err(invalid_receipt());
        }
        return completion_receipt_reported_for_max(completed, Some(actions.len()), max);
    }
    if message.len() > 4096
        || actions.len() > MAX_UI_STEPS
        || !completed.facts.is_empty()
        || completed.output.is_some()
    {
        return Err(invalid_receipt());
    }
    // Rejections before batch admission and interrupted native workers have no structured receipt.
    if !message.trim_start().starts_with('{')
        && !matches!(
            completed.result,
            Class::Verified | Class::ChangedButUnverified
        )
    {
        return Ok(ReportedBatchReceipt {
            receipt: None,
            observation: None,
        });
    }
    let body: UiReceipt = serde_json::from_str(message).map_err(|_| invalid_receipt())?;
    let total = actions.len();
    let mut observed = BatchExecutionObservation::default();
    let (count, checks) = match body {
        UiReceipt::Completed {
            execution_status,
            verification_status,
            completed_steps,
            checks,
        } => {
            if execution_status != "dispatch_completed"
                || verification_status != "unverified"
                || completed.result != Class::ChangedButUnverified
                || completed_steps != total
            {
                return Err(invalid_receipt());
            }
            (total, checks)
        }
        UiReceipt::StoppedOnError {
            phase,
            completed_steps,
            failed_step_number: k,
            effect,
            checks,
            error,
        } => {
            if k == 0 || k > total {
                return Err(invalid_receipt());
            }
            observed.failed_step = Some(k as u32);
            let valid = match phase.as_str() {
                "preflight" => {
                    completed_steps == 0
                        && effect == "no_effect"
                        && completed.result == Class::DefinitelyNotStarted
                }
                "execution" => {
                    completed_steps == k - 1
                        && match completed.result {
                            Class::DefinitelyNotStarted => k == 1 && effect == "no_effect",
                            Class::PartiallyApplied => k > 1 && effect == "no_effect",
                            Class::OutcomeUnknown => effect == "may_have_effect",
                            _ => false,
                        }
                }
                "verification" => {
                    observed.verification_stop = true;
                    completed_steps == k - 1
                        && completed.result == Class::OutcomeUnknown
                        && effect == "may_have_effect"
                        && error.kind.is_none()
                        && error.code.is_none()
                        && checks.last().is_some_and(|check| {
                            check.step == k
                                && check.stops_batch(total)
                                && error.message == check.stop_message(total)
                        })
                }
                _ => false,
            };
            if !valid {
                return Err(invalid_receipt());
            }
            (completed_steps, checks)
        }
    };
    observed.completed_steps = Some(count as u32);
    let mut checks = checks.into_iter();
    for (i, step) in actions
        .iter()
        .take(count + usize::from(observed.verification_stop))
        .enumerate()
    {
        let ComputerActionKind::UiInApplication { action, .. } = &step.action else {
            return Err(invalid_receipt());
        };
        if !requires_ui_check(action) {
            continue;
        }
        let check = checks.next().ok_or_else(invalid_receipt)?;
        if check.step != i + 1 || check.stops_batch(total) != (i == count) {
            return Err(invalid_receipt());
        }
        match check.state {
            UiCheckState::AlreadySatisfied
                if matches!(
                    action,
                    UiSemanticAction::Toggle { .. } | UiSemanticAction::SetExpanded { .. }
                ) =>
            {
                observed.no_write_mask |= 1 << i
            }
            UiCheckState::AlreadySatisfied => return Err(invalid_receipt()),
            UiCheckState::Matched => observed.matched_mask |= 1 << i,
            _ => {}
        }
    }
    if checks.next().is_some() {
        return Err(invalid_receipt());
    }
    Ok(ReportedBatchReceipt {
        receipt: Some((observed.failed_step.is_some(), message.to_owned())),
        observation: Some(observed),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::{ObjectKind, ObjectRef};

    fn steps(actions: Vec<UiSemanticAction>) -> Vec<ComputerActionStep> {
        let application = ObjectRef {
            token: "app".into(),
            object_kind: ObjectKind::Application,
            snapshot_id: "s".into(),
        };
        actions
            .into_iter()
            .enumerate()
            .map(|(i, action)| ComputerActionStep {
                target: ObjectRef {
                    token: i.to_string(),
                    object_kind: ObjectKind::UiElement,
                    ..application.clone()
                },
                action: ComputerActionKind::UiInApplication {
                    application: application.clone(),
                    action,
                },
                before_summary: String::new(),
                after_intent: String::new(),
                verification: String::new(),
            })
            .collect()
    }
    fn native(body: Value, result: Class) -> ComputerActionCompleted {
        ComputerActionCompleted {
            work_id: "42".into(),
            action_request_id: "call".into(),
            execution_generation: "g".into(),
            message: Some(body.to_string()),
            result,
            facts: vec![],
            output: None,
        }
    }
    #[test]
    fn numeric_changes_require_readback_and_expansion_may_already_match() {
        let actions = steps(vec![
            UiSemanticAction::SetRangeValue { value: -5.5 },
            UiSemanticAction::SetExpanded { desired: false },
        ]);
        let mut body = json!({"status":"completed","execution_status":"dispatch_completed","verification_status":"unverified","completed_steps":2,"checks":[{"step":1,"state":"matched"},{"step":2,"state":"already_satisfied"}]});
        let checked =
            |body| completion_for_actions(&native(body, Class::ChangedButUnverified), &actions);
        let observed = checked(body.clone()).unwrap().observation.unwrap();
        assert_eq!((observed.matched_mask, observed.no_write_mask), (1, 2));
        body["checks"][0]["state"] = json!("already_satisfied");
        assert!(checked(body.clone()).is_err());
        body["checks"][0]["state"] = json!("matched");
        body["checks"].as_array_mut().unwrap().pop();
        assert!(checked(body).is_err());
    }

    #[test]
    fn ui_checks_must_cover_the_sealed_actions_exactly() {
        use UiSemanticAction::*;
        let actions = steps(vec![
            Invoke,
            SetValue {
                value: "private".into(),
            },
            Focus,
            Select,
            Toggle { desired: true },
        ]);
        let mut body = json!({"status":"completed","execution_status":"dispatch_completed","verification_status":"unverified","completed_steps":5,"checks":[
            {"step":2,"state":"matched"},{"step":3,"state":"matched"},{"step":4,"state":"matched"},{"step":5,"state":"already_satisfied"}
        ]});
        let seen =
            completion_for_actions(&native(body.clone(), Class::ChangedButUnverified), &actions)
                .unwrap()
                .observation
                .unwrap();
        assert_eq!((seen.matched_mask, seen.no_write_mask), (0b1110, 0b10000));
        for (key, value) in [
            ("step", json!(1)),
            ("step", json!(3)),
            ("state", json!("already_satisfied")),
            ("state", json!("mismatched")),
            ("state", json!("unavailable")),
            ("value", json!("private")),
        ] {
            let mut invalid = body.clone();
            invalid["checks"][0][key] = value;
            assert!(
                completion_for_actions(&native(invalid, Class::ChangedButUnverified), &actions)
                    .is_err(),
                "{key}"
            );
        }
        for key in ["last_scroll", "toggle", "next", "actual_value"] {
            let mut invalid = body.clone();
            invalid[key] = json!("unexpected");
            assert!(
                completion_for_actions(&native(invalid, Class::ChangedButUnverified), &actions)
                    .is_err()
            );
        }
        body["checks"].as_array_mut().unwrap().pop();
        assert!(
            completion_for_actions(&native(body, Class::ChangedButUnverified), &actions).is_err()
        );
    }
    #[test]
    fn verification_stops_have_an_inclusive_check_but_exclusive_completed_count() {
        let actions = steps(vec![
            UiSemanticAction::Focus,
            UiSemanticAction::Select,
            UiSemanticAction::Invoke,
        ]);
        for state in [UiCheckState::Unavailable, UiCheckState::Mismatched] {
            let last = UiCheck { step: 2, state };
            let body = json!({"status":"stopped_on_error","phase":"verification","failed_step_number":2,"completed_steps":1,"effect":"may_have_effect",
                "checks":[{"step":1,"state":"matched"},last],"error":{"message":last.stop_message(3)}});
            let receipt = native(body.clone(), Class::OutcomeUnknown);
            let report = completion_for_actions(&receipt, &actions).unwrap();
            let observation = report.observation.unwrap();
            assert_eq!(observation.failed_step, Some(2));
            assert_eq!(observation.completed_steps, Some(1));
            assert!(observation.verification_stop);
            assert_eq!(
                report.receipt,
                completion_receipt_for_max(&receipt, None, MAX_UI_STEPS).unwrap()
            );
            assert_eq!(report.receipt, Some((true, body.to_string())));
            assert_eq!(
                crate::chat::device_result_status(
                    "desktop_run_ui_actions",
                    &body.to_string(),
                    true
                ),
                desk_agent_protocol::agent_event::ToolStatus::Unknown
            );
            for (key, value) in [
                ("completed_steps", json!(2)),
                ("failed_step_number", json!(3)),
                ("effect", json!("no_effect")),
                ("error", json!({"message":"injected"})),
            ] {
                let mut bad = body.clone();
                bad[key] = value;
                assert!(
                    completion_for_actions(&native(bad, Class::OutcomeUnknown), &actions).is_err()
                );
            }
        }
    }
    #[test]
    fn single_action_cannot_bypass_validation_or_claim_a_business_result() {
        let actions = steps(vec![UiSemanticAction::Focus]);
        let body = json!({"status":"completed","execution_status":"dispatch_completed","verification_status":"unverified","completed_steps":1,"checks":[{"step":1,"state":"matched"}]});
        assert!(completion_for_actions(&native(body, Class::Verified), &actions).is_err());
        let mut receipt = native(json!(null), Class::ChangedButUnverified);
        for value in [None, Some("{".into()), Some("accepted".into())] {
            receipt.message = value;
            assert!(completion_for_actions(&receipt, &actions).is_err());
        }
        receipt.result = Class::DefinitelyNotStarted;
        assert!(
            completion_for_actions(&receipt, &actions)
                .unwrap()
                .receipt
                .is_none()
        );
    }
}
