//! Model-only batch surface, expanded into a sealed native action sequence.
mod readback;
use crate::chat::{ChatMessage, ToolCall, ToolSpec};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    computer_use::{
        ComputerActionKind, ComputerActionStep, MAX_BACKGROUND_INPUT_STEPS, MAX_UI_ACTION_STEPS,
    },
};
pub use readback::*;
use serde_json::{Value, json};

pub const MAX_UI_STEPS: usize = MAX_UI_ACTION_STEPS;
pub const MAX_BACKGROUND_STEPS: usize = MAX_BACKGROUND_INPUT_STEPS;
pub const MAX_STEPS: usize = MAX_BACKGROUND_STEPS;

pub fn max_steps_for_tool(tool: &str) -> usize {
    if matches!(tool, "desktop_send_background_input") {
        MAX_BACKGROUND_STEPS
    } else {
        MAX_UI_STEPS
    }
}

pub fn max_steps_for_actions(actions: &[ComputerActionStep]) -> Option<usize> {
    match actions.first().map(|step| &step.action) {
        Some(ComputerActionKind::UiInApplication { .. }) => Some(MAX_UI_STEPS),
        Some(ComputerActionKind::BackgroundInput { .. }) => Some(MAX_BACKGROUND_STEPS),
        _ => None,
    }
}

pub fn supports(name: &str) -> bool {
    matches!(
        name,
        "desktop_run_ui_actions" | "desktop_send_background_input"
    )
}
fn invalid(path: &str, detail: impl std::fmt::Display) -> AgentError {
    invalid_for_tool("", path, detail)
}

fn invalid_for_tool(tool_name: &str, path: &str, detail: impl std::fmt::Display) -> AgentError {
    let format_hint = match tool_name {
        "desktop_send_background_input" => format!(
            "Background format (1–{MAX_BACKGROUND_STEPS} steps): {{\"window_id\":\"<window>\",\"steps\":[{{\"kind\":\"type_text\",\"text\":\"hello\"}}]}}."
        ),
        "desktop_run_ui_actions" => format!(
            "Required UI format (1–{MAX_UI_STEPS} steps): {{\"steps\":[{{\"element_id\":\"<control>\",\"action\":{{\"kind\":\"invoke\"}}}}]}}."
        ),
        _ => format!(
            "Required UI format (1–{MAX_UI_STEPS} steps): {{\"steps\":[{{\"element_id\":\"<control>\",\"action\":{{\"kind\":\"invoke\"}}}}]}}. Background format (1–{MAX_BACKGROUND_STEPS} steps): {{\"window_id\":\"<window>\",\"steps\":[{{\"kind\":\"type_text\",\"text\":\"hello\"}}]}}."
        ),
    };
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: format!("Invalid batch at {path}: {detail}. {format_hint} No step was executed."),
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
    let err = |path: &str, detail: &str| invalid_for_tool(&call.name, path, detail);
    if call.arguments_json.len() > 64 * 1024 {
        return Err(err("$", "batch exceeds 64 KiB"));
    }
    let value: Value =
        serde_json::from_str(&call.arguments_json).map_err(|e| err("$", &e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| err("$", "expected object"))?;
    let background = call.name == "desktop_send_background_input";
    for key in obj.keys() {
        if !matches!(key.as_str(), "application_id" | "steps")
            && (!background || key != "window_id")
        {
            return Err(err(key, "unexpected field"));
        }
    }
    if !value["application_id"].is_string() || (background && !value["window_id"].is_string()) {
        return Err(err(
            "$",
            "observed application_id and, for background input, window_id are required",
        ));
    }
    let max_steps = max_steps_for_tool(&call.name);
    let steps = value["steps"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= max_steps)
        .ok_or_else(|| err("steps", &format!("expected 1–{max_steps} steps")))?;
    let mut resolved = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let path = format!("steps[{}] (step {})", index, index + 1);
        let step = step
            .as_object()
            .ok_or_else(|| err(&path, "expected object"))?;
        let args = if background {
            if step.contains_key("action")
                || step.contains_key("application_id")
                || step.contains_key("window_id")
            {
                return Err(err(
                    &path,
                    "background step must be a direct action object without action/application_id/window_id wrapper",
                ));
            }
            let mut action = Value::Object(step.clone());
            if action.get("kind").and_then(Value::as_str) == Some("key_press")
                && let Some(key) = action.get("key").and_then(Value::as_str)
                && let Some(canonical) =
                    desk_agent_protocol::background_input::canonical_key_name(key)
            {
                action["key"] = Value::String(canonical.into());
            }
            json!({
                "application_id": value["application_id"],
                "window_id": value["window_id"],
                "action": action,
            })
        } else {
            if step
                .keys()
                .any(|k| !matches!(k.as_str(), "action" | "element_id"))
                || !step.contains_key("action")
                || !step.contains_key("element_id")
            {
                return Err(err(
                    &path,
                    "allowed fields for desktop_run_ui_actions step: element_id and action",
                ));
            }
            let mut args = Value::Object(step.clone());
            args["application_id"] = value["application_id"].clone();
            args
        };
        let child = crate::ui_model_ids::resolve_single_call_with_references(
            &ToolCall {
                arguments_json: args.to_string(),
                ..call.clone()
            },
            history,
            now,
            expected,
        )
        .map_err(|e| err(&path, &e.message))?;
        // Validate the entire sequence before any approval reservation or dispatch.
        if background {
            crate::provider_preflight::background_input_from_call(&child)
                .map_err(|e| err(&path, &e.message))?;
        } else {
            crate::provider_preflight::ui_action_from_call(&child)
                .map_err(|e| err(&path, &e.message))?;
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
    let err = |path: &str, detail: &str| invalid_for_tool(&call.name, path, detail);
    let mut first: Value =
        serde_json::from_str(&call.arguments_json).map_err(|e| err("$", &e.to_string()))?;
    let remaining = first
        .as_object_mut()
        .ok_or_else(|| err("$", "expected object"))?
        .remove("remaining_steps");
    let max_steps = max_steps_for_tool(&call.name);
    let mut args = vec![first];
    if let Some(remaining) = remaining {
        let tail = remaining
            .as_array()
            .ok_or_else(|| err("remaining_steps", "expected array"))?;
        if tail.len() >= max_steps {
            return Err(err("steps", "too many steps"));
        }
        args.extend(tail.iter().cloned());
    }
    let app = args[0]["application"].clone();
    let window = args[0]["target"].clone();
    let mut output = Vec::new();
    for (index, args) in args.into_iter().enumerate() {
        if args.get("remaining_steps").is_some()
            || args["application"] != app
            || (call.name == "desktop_send_background_input" && args["target"] != window)
        {
            return Err(err(
                &format!("steps[{index}]"),
                "all steps must use the same application and background window",
            ));
        }
        let child = ToolCall {
            arguments_json: args.to_string(),
            ..call.clone()
        };
        let (target, action) = if call.name == "desktop_run_ui_actions" {
            let (target, action) = crate::provider_preflight::ui_action_from_call(&child)?;
            (
                target,
                desk_agent_protocol::computer_use::ComputerActionKind::UiInApplication {
                    application: serde_json::from_value(app.clone())
                        .map_err(|e| err("application", &e.to_string()))?,
                    action,
                },
            )
        } else if call.name == "desktop_send_background_input" {
            let (target, input) = crate::provider_preflight::background_input_from_call(&child)?;
            (
                target,
                desk_agent_protocol::computer_use::ComputerActionKind::BackgroundInput {
                    application: serde_json::from_value(app.clone())
                        .map_err(|e| err("application", &e.to_string()))?,
                    input,
                    geometry: serde_json::from_value(args["geometry"].clone())
                        .map_err(|e| err("geometry", &e.to_string()))?,
                },
            )
        } else {
            return Err(err("tool", "not an application batch"));
        };
        let verification = match &action {
            ComputerActionKind::UiInApplication { action, .. } if requires_ui_check(action) => {
                "Compare the target control locally as part of this action. Return only the match status, never the observed value. Application effects remain unverified."
            }
            _ => {
                "Report native API/event dispatch only. Inspect the application to verify effects."
            }
        };
        output.push(ComputerActionStep {
            target,
            action,
            before_summary: format!("Observed target for step {}", index + 1),
            after_intent: format!("Execute step {} in order", index + 1),
            verification: verification.into(),
        });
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
    let background = tool.name == "desktop_send_background_input";
    let max_steps = max_steps_for_tool(&tool.name);
    let p = &tool.parameters_schema["properties"];
    let steps_schema = if background {
        json!({"type":"array","minItems":1,"maxItems":max_steps,"items":p["action"]})
    } else {
        json!({"type":"array","minItems":1,"maxItems":max_steps,
            "description":"For a stable keypad, map each requested digit and operator to exactly one observed button in order. Reuse the same ID for repeated digits. Include any requested clear once at the start, never between operands. Include equals last only for evaluation. Check the sequence against the request before sending one batch.",
            "items":{"type":"object","properties":{"element_id":p["element_id"],"action":p["action"]},"required":["element_id","action"],"additionalProperties":false}})
    };
    let mut properties = json!({"steps":steps_schema});
    if let Some(selector) = p.get("target_ref") {
        properties["target_ref"] = selector.clone();
    }
    let mut required = vec!["steps"];
    if background {
        properties["window_id"] = p["window_id"].clone();
        required.push("window_id");
    }
    tool.parameters_schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    tool.description = format!(
        "Execute {} steps in order in one approved app. The host derives the app from the observed targets. Use steps even for one action. {} application_scope must cover ALL actions. One grant use and one writer lease per batch. No rollback or write retries. Preflight rejection runs nothing. Otherwise receive completed count or first failed step/error. Stop on error, cancellation or unknown outcome. Earlier steps completed, later ones did not. Dispatch alone cannot verify application effects. For new windows, layout or async dependencies split the batch and inspect before continuing. Never invent IDs or demand failure acknowledgement. {}",
        if background {
            "background mouse/keyboard"
        } else {
            "semantic UI"
        },
        if background {
            "First inspect controls by localized/English name or role. Window discovery alone is insufficient. Prefer desktop_run_ui_actions with observed element_id for invoke/select/set_value. Use background input only when semantic actions are unavailable or impractical, using window_id. Coordinates require a fresh desktop_capture_screen window screenshot. Keyboard needs the app's input window. Never activate the app or move the real cursor."
        } else {
            "Batch all predictable actions requested on stable controls. Split before submissions, destructive effects or dependencies. Use observed element_id per step. Never invoke a window or an unmarked container. Use full names from unquoted + flags only (i invoke, t toggle, s select, v set_value, r scroll, f focus, n set_range_value, x set_expanded). For +itf use invoke to activate, toggle to set a state or focus to request focus. select requires s even for a choice or selected item. Split the batch and inspect again if a step depends on changed focus. Prefer semantic UI over background input. Local checks cover set_value, set_range_value, set_expanded, toggle, focus and select at that step only. Do not recheck matched or already_satisfied fields without a new reason. Mismatch or unavailable stops later steps. Inspect only uncertain targets before replanning. Verify save and other effects separately."
        },
        if background {
            "Click/double_click takes element_id OR position {x,y} in original window screenshot pixels, not percentages (top-left origin, x < width, y < height). Prefer desktop_run_ui_actions set_value for full fields. Use Unicode type_text (NUL rejected) for insertion/editing or if set_value is unavailable. key_press uses named keys/modifiers. Batch up to 64 sequential clicks, keys and text steps, then verify. Scroll requires position {x,y}, never element_id. Choose content away from sidebars, toolbars and dividers. AXScrollArea alone cannot identify the region. Use horizontal_pixels/vertical_pixels (-300 moves 300 pixels down, -6 only 6). last_scroll reports dispatch position only. Compare identifiable content via UI or screenshot. If unchanged, reassess the target before changing distance/direction. Report repeated failures, consider semantic alternatives, never replay the batch. Avoid ineffective TextEdit background Command+A. Mouse support is experimental."
        } else {
            "Never use it for secure/password fields or an action absent from the inspected node's + action list. set_value uses action {kind: set_value, params: {value: text}}; for macOS native dates the value is RFC3339 with offset, YYYY-MM-DD to keep the local time, or HH:MM[:SS] to keep the local date. For numeric controls use {kind: set_range_value, params: {value: 37.5}} within the observed range. Never infer units from formatted text. toggle and set_expanded use params.desired (boolean). After expanding, inspect the newly shown choices. Verify the selected form value separately from navigation. invoke/select/focus need only kind. Scroll requires an observed element exposing scroll and params {horizontal,vertical}: each axis is 0 for none, -1/+1 for a small increment, -2/+2 for a large increment. Positive moves right/down; negative left/up. At least one axis must be nonzero. These are discrete increments, never pixel distances. Inspect after scrolling. Do not retry unchanged content automatically."
        }
    );
}

/// Validate the compact native receipt without asserting semantic UI success.
pub fn completion_receipt(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
) -> Result<Option<(bool, String)>, AgentError> {
    completion_receipt_for_max(completed, expected_steps, MAX_STEPS)
}

pub fn completion_receipt_for_max(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
    max_steps: usize,
) -> Result<Option<(bool, String)>, AgentError> {
    completion_receipt_reported_for_max(completed, expected_steps, max_steps)
        .map(|result| result.receipt)
}

/// Counts originate in the same validated receipt parse as the business result.
/// Missing optional counts remain unknown; no message text enters observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BatchExecutionObservation {
    pub completed_steps: Option<u32>,
    pub failed_step: Option<u32>,
    pub no_write_mask: u64,
    pub matched_mask: u64,
    pub verification_stop: bool,
}

pub struct ReportedBatchReceipt {
    pub receipt: Option<(bool, String)>,
    pub observation: Option<BatchExecutionObservation>,
}

pub fn completion_receipt_reported(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
) -> Result<ReportedBatchReceipt, AgentError> {
    completion_receipt_reported_for_max(completed, expected_steps, MAX_STEPS)
}

pub fn completion_receipt_reported_for_max(
    completed: &desk_agent_protocol::computer_use::ComputerActionCompleted,
    expected_steps: Option<usize>,
    max_steps: usize,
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
    let failed = match value["status"].as_str() {
        Some("completed") if value["completed_steps"].as_u64().is_some() => false,
        Some("stopped_on_error")
            if value["failed_step_number"].as_u64().is_some()
                && value["error"]["message"].is_string() =>
        {
            true
        }
        _ => {
            return Ok(ReportedBatchReceipt {
                receipt: None,
                observation: None,
            });
        }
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
        || number > max_steps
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
            ..Default::default()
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
    if value["phase"] == "verification" {
        return class == Class::OutcomeUnknown
            && value["effect"] == "may_have_effect"
            && value["completed_steps"].as_u64() == Some((failed_step - 1) as u64)
            && value["checks"]
                .as_array()
                .and_then(|checks| checks.last())
                .is_some_and(|check| {
                    check["step"] == failed_step
                        && matches!(check["state"].as_str(), Some("mismatched" | "unavailable"))
                });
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
    compact_failed_for_max(value, MAX_STEPS)
}

pub fn compact_failed_for_max(value: &Value, max_steps: usize) -> Option<bool> {
    match value["status"].as_str() {
        Some("completed")
            if value["completed_steps"]
                .as_u64()
                .is_some_and(|n| n > 0 && n <= max_steps as u64) =>
        {
            Some(false)
        }
        Some("stopped_on_error")
            if value["failed_step_number"]
                .as_u64()
                .is_some_and(|n| n > 0 && n <= max_steps as u64)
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

        // Enforce 20-step ceiling for UI actions vs 64-step ceiling for background input.
        completed.result = ComputerActionResultClass::ChangedButUnverified;
        for steps in [20usize, 21, 64] {
            completed.message =
                Some(json!({"status":"completed","completed_steps":steps}).to_string());
            assert_eq!(
                completion_receipt_for_max(&completed, Some(steps), MAX_UI_STEPS).is_ok(),
                steps <= MAX_UI_STEPS
            );
            assert!(
                completion_receipt_for_max(&completed, Some(steps), MAX_BACKGROUND_STEPS).is_ok()
            );
        }
        completed.message = Some(json!({"status":"completed","completed_steps":65}).to_string());
        assert!(completion_receipt_for_max(&completed, Some(65), MAX_BACKGROUND_STEPS).is_err());
        assert!(
            compact_failed_for_max(
                &json!({"status":"completed","completed_steps":65}),
                MAX_BACKGROUND_STEPS
            )
            .is_none()
        );

        let err =
            invalid_for_tool("desktop_send_background_input", "steps", "too many steps").message;
        assert!(err.contains("1–64 steps"), "{err}");
        assert!(!err.contains("1–20 steps"), "{err}");
        let ui_err = invalid_for_tool("desktop_run_ui_actions", "steps", "too many steps").message;
        assert!(ui_err.contains("1–20 steps"), "{ui_err}");
    }
}
