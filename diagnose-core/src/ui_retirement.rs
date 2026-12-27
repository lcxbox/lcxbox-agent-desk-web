//! Associate a frozen UI result with opaque, device-issued lifecycle checks.
//! The model cannot request checks or turn a retirement into a new target.
use crate::{
    chat::{ChatMessage, ToolCall, ToolCallRef},
    model_context::tool_history::{self, Replay},
    seam::ToolRunOutput,
    session::PersistedAgentSession,
    ui_references::UiReferenceState,
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, ContextKind, OperationInput, OperationOutput, ReadContextOutput,
    agent_event::ToolStatus,
    capability_grant::CapabilityGrant,
    computer_use::{
        MAX_UI_RETIREMENT_CANDIDATES, ObjectKind, UiInspectOutput, UiInspectParams,
        UiRetirementTarget,
    },
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Only a general device observation may cover more than the requested root.
pub fn allowed(call: &ToolCall, grant: &CapabilityGrant) -> bool {
    call.name == crate::tool_names::DESKTOP_INSPECT_UI
        && grant.tool_name == crate::tool_names::DESKTOP_INSPECT_UI
        && grant.canonical_input_digest_sha256.is_none()
        && grant.resource_scope == ["target:current_device"]
        && grant.operation_scope == ["observe"]
        && serde_json::from_str::<Value>(&call.arguments_json).is_ok_and(|v| v["wait"].is_null())
}

pub(crate) fn device(message: &ChatMessage) -> Option<&str> {
    message
        .data_envelope
        .as_ref()?
        .provenance
        .source_object_id
        .as_deref()?
        .strip_suffix(message.tool_call_id.as_deref()?)?
        .strip_suffix(':')
}

/// Recover the executed selector, including defaults, from the recorded model call.
pub(crate) fn params(call: &ToolCallRef, refs: &UiReferenceState) -> Option<UiInspectParams> {
    if call.name != crate::tool_names::DESKTOP_INSPECT_UI {
        return None;
    }
    let mut args: Value = serde_json::from_str(&call.arguments_json).ok()?;
    args.as_object_mut()?.remove("target_ref");
    let mut expected = Vec::new();
    if args.get("root").is_none() {
        refs.expand_arguments(&call.name, &mut args, &mut expected)
            .ok()?;
    }
    let mut native = ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments_json: args.to_string(),
    };
    if args.get("root_id").is_some() {
        native =
            crate::ui_model_ids::resolve_single_call_with_references(&native, &[], 0, &expected)
                .ok()?;
    }
    let (_, OperationInput::ReadContext(input)) =
        crate::read_tools::build_read_operation(&native).ok()?
    else {
        return None;
    };
    let ContextKind::DesktopUiInspect(mut params) = input.kind else {
        return None;
    };
    if params.query.as_ref().is_some_and(|q| q.has_filters()) || params.element_only {
        params.overview = false;
    }
    Some(params)
}

fn targets(
    message: &ChatMessage,
    call: &ToolCallRef,
    refs: &UiReferenceState,
) -> Vec<UiRetirementTarget> {
    let Ok(OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui))) =
        serde_json::from_str(&message.text)
    else {
        return vec![];
    };
    observed_targets(&ui, params(call, refs).as_ref())
}

/// The application is an independent candidate, even for a window-rooted read.
pub(crate) fn observed_targets(
    ui: &UiInspectOutput,
    selection: Option<&UiInspectParams>,
) -> Vec<UiRetirementTarget> {
    let Some(application) = ui.application_token.as_ref().filter(|t| !t.is_empty()) else {
        return vec![];
    };
    let mut nodes = ui.nodes.iter().chain(ui.focus_node.as_deref());
    let Some(first) = nodes.clone().next() else {
        return vec![];
    };
    let mut result = vec![UiRetirementTarget {
        application: application.clone(),
        window: None,
    }];
    let Some(root) = selection.and_then(|p| p.root.as_ref()) else {
        return result;
    };
    let window = match root.object_kind {
        ObjectKind::Window => root,
        ObjectKind::UiElement => {
            let Some(window) = &first.location.window else {
                return result;
            };
            if !nodes
                .clone()
                .all(|n| n.location.window.as_ref() == Some(window))
            {
                return result;
            }
            window
        }
        // An application-wide query can happen to match a single window.
        _ => return result,
    };
    if window.object_kind == ObjectKind::Window
        && !window.token.is_empty()
        && root.snapshot_id == window.snapshot_id
        && nodes.all(|n| {
            n.object_ref.snapshot_id == window.snapshot_id
                && n.location.window.as_ref().is_none_or(|w| w == window)
        })
        && ui
            .owner_selectable_windows
            .iter()
            .all(|w| &w.object_ref == window)
    {
        result.push(UiRetirementTarget {
            application: application.clone(),
            window: Some(window.token.clone()),
        });
    }
    result
}

/// Select only previously delivered observations in the issuing policy.
/// The original call, not the probe list, remains the model's selector.
pub fn candidates(
    session: &PersistedAgentSession,
    device_id: &str,
    call: &ToolCall,
) -> Vec<UiRetirementTarget> {
    let Some(entry) = session
        .model_context_state
        .entries
        .iter()
        .max_by_key(|e| e.last_used_session_version)
    else {
        return vec![];
    };
    if entry.tools.active.is_empty()
        || call.name != crate::tool_names::DESKTOP_INSPECT_UI
        || session.model_context_state.entries.iter().any(|e| {
            e.policy_key != entry.policy_key
                && e.last_used_session_version == entry.last_used_session_version
        })
    {
        return vec![];
    }
    let mut calls = HashMap::new();
    let mut checks = Vec::new();
    let mut seen = HashSet::new();
    let mut retired = HashSet::new();
    let mut step = 0;
    let history = &session.conversation;
    let start = entry.checkpoint.as_ref().map_or(0, |cp| {
        history
            .iter()
            .rposition(|m| m.message_id == cp.v1().covered_through_message_id)
            .map_or(history.len(), |i| i + 1)
    });
    for m in &history[start..] {
        for c in &m.tool_calls {
            if c.name == crate::tool_names::DESKTOP_INSPECT_UI {
                calls.insert(&c.id, c);
            }
        }
        if tool_history::name(m) != Some(crate::tool_names::DESKTOP_INSPECT_UI)
            || device(m) != Some(device_id)
        {
            continue;
        }
        step += 1;
        retired.extend(m.ui_retirements.iter());
        let Some(d) = entry.tools.active.get(&m.message_id) else {
            continue;
        };
        if !matches!(d.replay, Replay::Full | Replay::Observation)
            || !tool_history::eligible(m)
            || m.tool_status != Some(ToolStatus::Completed)
            || m.tool_ok == Some(false)
            || !m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
        {
            continue;
        }
        let Some(c) = m.tool_call_id.as_ref().and_then(|id| calls.get(id)) else {
            continue;
        };
        for target in targets(m, c, &session.ui_references) {
            if seen.insert(target.clone()) {
                checks.push(target);
            }
        }
    }
    checks.retain(|t| {
        !retired.contains(t)
            && !retired.contains(&UiRetirementTarget {
                application: t.application.clone(),
                window: None,
            })
    });
    if !checks.is_empty() {
        let offset = step % checks.len();
        checks.rotate_left(offset);
        // Reserve the last slot for the requested root when it would otherwise
        // miss this round. A tighter grant can still rotate the first slot.
        if checks.len() > MAX_UI_RETIREMENT_CANDIDATES
            && let Ok(args) = serde_json::from_str::<Value>(&call.arguments_json)
            && let Some(token) = args["root"]["token"].as_str()
            && let Some(pos) = checks
                .iter()
                .position(|target| target.window.as_deref().unwrap_or(&target.application) == token)
            && pos >= MAX_UI_RETIREMENT_CANDIDATES
        {
            checks.swap(pos, MAX_UI_RETIREMENT_CANDIDATES - 1);
        }
        checks.truncate(MAX_UI_RETIREMENT_CANDIDATES);
    }
    checks
}

/// Both hosts call this after validating the full payload and before publishing it.
pub fn extract(
    output: &mut ToolRunOutput,
    candidates: &[UiRetirementTarget],
) -> Result<(), AgentError> {
    let invalid = || AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: "Invalid desktop UI lifecycle receipt".into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    };
    let mut value = serde_json::from_str(&output.content).map_err(|_| invalid())?;
    let OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui)) = &mut value else {
        return Ok(());
    };
    if ui.retirements.is_empty() {
        return Ok(());
    }
    if ui.wait.is_some()
        || ui.retirements.len() > candidates.len()
        || ui
            .retirements
            .iter()
            .enumerate()
            .any(|(i, t)| !candidates.contains(t) || ui.retirements[..i].contains(t))
    {
        return Err(invalid());
    }
    let facts = std::mem::take(&mut ui.retirements);
    output.content = serde_json::to_string(&value).map_err(|_| invalid())?;
    output.ui_retirements = facts;
    Ok(())
}

#[cfg(test)]
mod tests;
