//! Model-only batch surface, expanded into a sealed native action sequence.
use crate::chat::{ChatMessage, ToolCall, ToolSpec};
use desk_agent_protocol::{AgentError, AgentErrorKind, computer_use::ComputerActionStep};
use serde_json::{Value, json};

pub const MAX_STEPS: usize = 20;
pub fn supports(name: &str) -> bool {
    matches!(name, "execute_ui_actions" | "send_background_input")
}
fn invalid(path: &str, detail: impl std::fmt::Display) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: format!(
            "Invalid batch at {path}: {detail}. Required UI format: {{\"application_id\":\"<app>\",\"steps\":[{{\"element_id\":\"<control>\",\"action\":{{\"kind\":\"invoke\"}}}}]}}. Background format: {{\"application_id\":\"<app>\",\"window_id\":\"<window>\",\"steps\":[{{\"action\":{{\"kind\":\"type_text\",\"text\":\"hello\"}}}}]}}. Use 1–20 steps. No step was executed."
        ),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

pub(crate) fn resolve_with_references(
    call: &ToolCall,
    history: &[ChatMessage],
    now: u64,
    expected: &[Value],
) -> Result<ToolCall, AgentError> {
    if call.arguments_json.len() > 64 * 1024 {
        return Err(invalid("$", "batch exceeds 64 KiB"));
    }
    let value: Value = serde_json::from_str(&call.arguments_json).map_err(|e| invalid("$", e))?;
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("$", "expected object"))?;
    let background = call.name == "send_background_input";
    for key in obj.keys() {
        if !matches!(key.as_str(), "application_id" | "steps")
            && (!background || key != "window_id")
        {
            return Err(invalid(key, "unexpected field"));
        }
    }
    if !value["application_id"].is_string() || (background && !value["window_id"].is_string()) {
        return Err(invalid(
            "$",
            "observed application_id and, for background input, window_id are required",
        ));
    }
    let steps = value["steps"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= MAX_STEPS)
        .ok_or_else(|| invalid("steps", "expected 1–20 steps"))?;
    let mut resolved = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let path = format!("steps[{}] (step {})", index, index + 1);
        let step = step
            .as_object()
            .ok_or_else(|| invalid(&path, "expected object"))?;
        if step
            .keys()
            .any(|k| k != "action" && (k != "element_id" || background))
            || !step.contains_key("action")
        {
            return Err(invalid(
                &path,
                "allowed fields: action; UI also requires element_id",
            ));
        }
        let mut args = Value::Object(step.clone());
        args["application_id"] = value["application_id"].clone();
        if background {
            args["window_id"] = value["window_id"].clone();
        }
        let child = crate::ui_model_ids::resolve_single_call_with_references(
            &ToolCall {
                arguments_json: args.to_string(),
                ..call.clone()
            },
            history,
            now,
            expected,
        )
        .map_err(|e| invalid(&path, e.message))?;
        // Validate the entire sequence before any approval reservation or dispatch.
        if background {
            crate::provider_preflight::background_input_from_call(&child)
                .map_err(|e| invalid(&path, e.message))?;
        } else {
            crate::provider_preflight::ui_action_from_call(&child)
                .map_err(|e| invalid(&path, e.message))?;
        }
        resolved.push(serde_json::from_str::<Value>(&child.arguments_json).unwrap());
    }
    let mut first = resolved.remove(0);
    first["remaining_steps"] = json!(resolved);
    Ok(ToolCall {
        arguments_json: first.to_string(),
        ..call.clone()
    })
}

/// Expand only server-resolved arguments; native ownership is checked on the edge.
pub fn actions(call: &ToolCall) -> Result<Vec<ComputerActionStep>, AgentError> {
    let mut first: Value =
        serde_json::from_str(&call.arguments_json).map_err(|e| invalid("$", e))?;
    let remaining = first
        .as_object_mut()
        .ok_or_else(|| invalid("$", "expected object"))?
        .remove("remaining_steps");
    let mut args = vec![first];
    if let Some(remaining) = remaining {
        let tail = remaining
            .as_array()
            .ok_or_else(|| invalid("remaining_steps", "expected array"))?;
        if tail.len() >= MAX_STEPS {
            return Err(invalid("steps", "too many steps"));
        }
        args.extend(tail.iter().cloned());
    }
    let app = args[0]["application"].clone();
    let window = args[0]["target"].clone();
    let mut output = Vec::new();
    for (index, args) in args.into_iter().enumerate() {
        if args.get("remaining_steps").is_some()
            || args["application"] != app
            || (call.name == "send_background_input" && args["target"] != window)
        {
            return Err(invalid(
                &format!("steps[{index}]"),
                "all steps must use the same application and background window",
            ));
        }
        let child = ToolCall {
            arguments_json: args.to_string(),
            ..call.clone()
        };
        let (target, action) = if call.name == "execute_ui_actions" {
            let (target, action) = crate::provider_preflight::ui_action_from_call(&child)?;
            (
                target,
                desk_agent_protocol::computer_use::ComputerActionKind::UiInApplication {
                    application: serde_json::from_value(app.clone())
                        .map_err(|e| invalid("application", e))?,
                    action,
                },
            )
        } else if call.name == "send_background_input" {
            let (target, input) = crate::provider_preflight::background_input_from_call(&child)?;
            (
                target,
                desk_agent_protocol::computer_use::ComputerActionKind::BackgroundInput {
                    application: serde_json::from_value(app.clone())
                        .map_err(|e| invalid("application", e))?,
                    input,
                    geometry: serde_json::from_value(args["geometry"].clone())
                        .map_err(|e| invalid("geometry", e))?,
                },
            )
        } else {
            return Err(invalid("tool", "not an application batch"));
        };
        output.push(ComputerActionStep {target,action,before_summary:format!("Observed target for step {}",index+1),after_intent:format!("Execute step {} in order",index+1),verification:"Report native API/event dispatch only. The agent must read UI or screenshot to verify the application state.".into()});
    }
    Ok(output)
}

pub fn operation_scope(steps: &[ComputerActionStep]) -> Vec<String> {
    let mut scope = Vec::new();
    for step in steps {
        let operation = match &step.action {
            desk_agent_protocol::computer_use::ComputerActionKind::UiInApplication {
                action,
                ..
            } => crate::application_ui::operation(action),
            desk_agent_protocol::computer_use::ComputerActionKind::BackgroundInput {
                input,
                ..
            } => crate::application_ui::operation_kind(input.kind()),
            _ => unreachable!("validated application actions"),
        };
        if !scope.contains(&operation) {
            scope.push(operation);
        }
    }
    scope
}

pub fn project_schema(tool: &mut ToolSpec) {
    if !supports(&tool.name) {
        return;
    }
    let background = tool.name == "send_background_input";
    let p = &tool.parameters_schema["properties"];
    let mut properties = json!({"application_id":p["application_id"],"steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"items":{"type":"object","properties":{"action":p["action"]},"required":["action"],"additionalProperties":false}}});
    let mut required = vec!["application_id", "steps"];
    if background {
        properties["window_id"] = p["window_id"].clone();
        required.push("window_id");
    } else {
        properties["steps"]["items"]["properties"]["element_id"] = p["element_id"].clone();
        properties["steps"]["items"]["required"] = json!(["element_id", "action"]);
    }
    tool.parameters_schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    tool.description = format!(
        "Execute {} steps in order in one approved application. Use steps even for one action; single-action tools are hidden. {} Reuse application_scope approval for ALL action kinds used. One batch consumes one grant use. The batch holds one writer lease; it is not a transaction and never rolls back. Stop on the first error, cancellation or unknown outcome; the result contains only the first failing step number/error, or the completed count. Earlier steps completed native dispatch and later steps did not run. A whole-batch preflight rejection means NO steps ran. No automatic retries or fixed delays between actions; wait only for the previous native API dispatch to return. If a later step depends on a new window, UI layout or asynchronous application result, end this batch, read UI/window screenshot and then construct a new batch. Do not invent future IDs. Dispatch success does not verify application state. Never ask the user to acknowledge a failed record. {}",
        if background {
            "background mouse/keyboard"
        } else {
            "semantic UI"
        },
        if background {
            "Before choosing background clicks, inspect the target controls by localized/English names or button roles. If the intended control exposes invoke/select/set_value, use execute_ui_actions with its observed element_id. A window-only query is not a control inspection. Only use background input when inspected semantic actions are absent or an actual semantic attempt is impractical; combine with a current read_current_screen window_id screenshot. Target window must be the application's input window for keyboard; never activate the app or move the real cursor."
        } else {
            "Use observed element_id for each step. Prefer semantic UI over background input."
        },
        if background {
            "Click/double_click: action contains exactly one element_id or position {x,y} in original window screenshot pixels, origin top-left (0,0), x < screenshot width and y < screenshot height; these are pixels, not percentages. Prefer execute_ui_actions set_value for full-field text writes on controls exposing set_value; use type_text (Unicode, NUL rejected) only for incremental insertion, cursor editing, or when set_value is unavailable. key_press uses named keys/modifiers. Scroll requires position {x,y}; element_id is not accepted. Choose a point inside the intended content using a current screenshot, avoiding sidebars, toolbars and dividers. AXScrollArea is only a candidate, not proof of the target region. The last_scroll receipt reports the dispatched pixel position, not verified content movement. After scrolling, read UI or a screenshot and compare identifiable content before claiming success. If unchanged, reconsider the target and choose a clearer point before increasing distance or changing direction. If repeated attempts fail, report that accurately and consider semantic alternatives; do not replay the whole batch. Scroll uses horizontal_pixels/vertical_pixels distances (e.g. vertical_pixels=-300 for 300 pixels down; -6 is only 6 pixels). TextEdit background Command+A is known ineffective; choose a different approach. Mouse support is experimental."
        } else {
            "Never use it for secure/password fields or an action absent from the inspected node's supported_actions. set_value uses action {kind: set_value, params: {value: text}}; for macOS native dates the value is RFC3339 with offset, YYYY-MM-DD to keep the local time, or HH:MM[:SS] to keep the local date. toggle uses params.desired. invoke/select/focus need only kind. Scroll requires an observed element exposing scroll and params {horizontal,vertical}: each axis is 0 for none, -1/+1 for a small increment, -2/+2 for a large increment. Positive moves right/down; negative left/up. At least one axis must be nonzero. These are discrete increments, never pixel distances. Inspect afterward; do not retry unchanged content automatically."
        }
    );
}

/// Validate the compact native receipt without asserting semantic UI success.
pub fn completion_receipt(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
) -> Result<Option<(bool, String)>, AgentError> {
    completion_receipt_reported(completed, expected_steps).map(|result| result.receipt)
}

/// Counts originate in the same validated receipt parse as the business result.
/// Missing optional counts remain unknown; no message text enters observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchExecutionObservation {
    pub completed_steps: Option<u32>,
    pub failed_step: Option<u32>,
}

pub struct ReportedBatchReceipt {
    pub receipt: Option<(bool, String)>,
    pub observation: Option<BatchExecutionObservation>,
}

pub fn completion_receipt_reported(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
) -> Result<ReportedBatchReceipt, AgentError> {
    use desk_agent_protocol::computer_use::ComputerActionResultClass as Class;
    let Some(message) = completed.message.as_deref() else {
        return Ok(ReportedBatchReceipt {
            receipt: None,
            observation: None,
        });
    };
    let Ok(value) = serde_json::from_str::<Value>(message) else {
        return Ok(ReportedBatchReceipt {
            receipt: None,
            observation: None,
        });
    };
    let Some(failed) = compact_failed(&value) else {
        return Ok(ReportedBatchReceipt {
            receipt: None,
            observation: None,
        });
    };
    let number = value[if failed {
        "failed_step_number"
    } else {
        "completed_steps"
    }]
    .as_u64()
    .unwrap_or(0) as usize;
    if message.len() > 4096
        || !completed.facts.is_empty()
        || completed.output.is_some()
        || number == 0
        || number > MAX_STEPS
        || expected_steps.is_some_and(|n| if failed { number > n } else { number != n })
        || if failed {
            !failure_class_matches(&value, completed.result, number)
                || !value["error"]["message"].is_string()
                || !matches!(
                    value["effect"].as_str(),
                    Some("no_effect" | "may_have_effect")
                )
        } else {
            completed.result != Class::ChangedButUnverified
        }
    {
        return Err(invalid("receipt", "invalid native batch receipt"));
    }
    Ok(ReportedBatchReceipt {
        receipt: Some((failed, message.into())),
        observation: Some(BatchExecutionObservation {
            completed_steps: value["completed_steps"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok()),
            failed_step: failed.then_some(number as u32),
        }),
    })
}

fn failure_class_matches(
    value: &Value,
    class: desk_agent_protocol::computer_use::ComputerActionResultClass,
    failed_step: usize,
) -> bool {
    use desk_agent_protocol::computer_use::ComputerActionResultClass as Class;
    if value["phase"] == "preflight" {
        return class == Class::DefinitelyNotStarted
            && value["effect"] == "no_effect"
            && value["completed_steps"].as_u64() == Some(0);
    }
    if value.get("phase").is_some() && value["phase"] != "execution" {
        return false;
    }
    let expected_count = failed_step.saturating_sub(1) as u64;
    let count_matches = value["completed_steps"].as_u64() == Some(expected_count);
    match class {
        // Older workers report a generic failure without a completed count.
        Class::Failed => value.get("completed_steps").is_none() || count_matches,
        Class::DefinitelyNotStarted => {
            count_matches && failed_step == 1 && value["effect"] == "no_effect"
        }
        Class::PartiallyApplied => {
            count_matches && failed_step > 1 && value["effect"] == "no_effect"
        }
        Class::OutcomeUnknown => count_matches && value["effect"] == "may_have_effect",
        _ => false,
    }
}

pub fn compact_failed(value: &Value) -> Option<bool> {
    match value["status"].as_str() {
        Some("completed")
            if value["completed_steps"]
                .as_u64()
                .is_some_and(|n| n > 0 && n <= MAX_STEPS as u64) =>
        {
            Some(false)
        }
        Some("stopped_on_error")
            if value["failed_step_number"]
                .as_u64()
                .is_some_and(|n| n > 0 && n <= MAX_STEPS as u64)
                && value["error"]["message"].is_string() =>
        {
            Some(true)
        }
        _ => None,
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use desk_agent_protocol::computer_use::*;
    #[test]
    fn failure_receipts_require_consistent_stage_effect_and_completed_count() {
        use ComputerActionResultClass as Class;
        for failed_step in [1, 2, MAX_STEPS] {
            for may_have_effect in [false, true] {
                let expected = if may_have_effect {
                    Class::OutcomeUnknown
                } else if failed_step == 1 {
                    Class::DefinitelyNotStarted
                } else {
                    Class::PartiallyApplied
                };
                let message = json!({
                    "status":"stopped_on_error", "failed_step_number":failed_step,
                    "completed_steps":failed_step-1,
                    "effect":if may_have_effect {"may_have_effect"} else {"no_effect"},
                    "error":{"message":"native dispatch stopped"}
                });
                for class in [
                    Class::DefinitelyNotStarted,
                    Class::PartiallyApplied,
                    Class::OutcomeUnknown,
                    Class::Verified,
                    Class::ChangedButUnverified,
                ] {
                    let mut completed = ComputerActionCompleted {
                        work_id: "1".into(),
                        action_request_id: "action".into(),
                        execution_generation: "generation".into(),
                        result: class,
                        facts: vec![],
                        output: None,
                        message: Some(message.to_string()),
                    };
                    let result = completion_receipt(&completed, Some(MAX_STEPS));
                    assert_eq!(
                        result.is_ok(),
                        class == expected,
                        "step={failed_step}, effect={may_have_effect}, class={class:?}"
                    );
                    if class == expected {
                        let (failed, receipt) = result.unwrap().unwrap();
                        assert!(failed);
                        assert_eq!(receipt, message.to_string());
                        for count in [Value::Null, json!(failed_step), json!(-1)] {
                            let mut invalid = message.clone();
                            invalid["completed_steps"] = count;
                            completed.message = Some(invalid.to_string());
                            assert!(completion_receipt(&completed, Some(MAX_STEPS)).is_err());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn compact_completion_checks_counts_class_and_has_no_step_list() {
        let mut completed = ComputerActionCompleted {
            work_id: "1".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            result: ComputerActionResultClass::ChangedButUnverified,
            facts: vec![],
            message: Some(json!({"status":"completed","completed_steps":2}).to_string()),
            output: None,
        };
        assert!(!completion_receipt(&completed, Some(2)).unwrap().unwrap().0);
        assert!(completion_receipt(&completed, Some(3)).is_err());
        completed.result = ComputerActionResultClass::Failed;
        assert!(completion_receipt(&completed, Some(2)).is_err());
        completed.message=Some(json!({"status":"stopped_on_error","failed_step_number":2,"effect":"may_have_effect","error":{"message":"AX rejected"}}).to_string());
        assert!(completion_receipt(&completed, Some(2)).unwrap().unwrap().0);
        assert!(completion_receipt(&completed, Some(1)).is_err());
    }
}
