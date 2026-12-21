//! Select a self-contained view per scope. Only later, independent tool batches
//! can supersede an already delivered observation.
use super::{
    ContextProtectionSet, ModelContextView, PinnedContextPolicy, group_messages_for_policy,
    tool_history::{
        ACTIVE_LIMIT, Delivery, Replay, UiReceiptReason, eligible, name, replaceable_batch,
    },
};
use crate::{
    chat::{ChatMessage, ChatRole},
    seam::ModelRequest,
    ui_references::UiReferenceState,
    ui_retirement::{device, observed_targets, params},
};
use desk_agent_protocol::{
    OperationOutput, ReadContextOutput,
    agent_event::ToolStatus,
    computer_use::{UiInspectOutput, UiInspectParams, UiRetirementTarget},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn scope(ui: &UiInspectOutput, selection: &UiInspectParams, device: &str) -> Option<Vec<u8>> {
    if selection.root.is_none()
        || selection.focused_only
        || selection.element_only
        || selection.overview
        || selection.wait.is_some()
        || ui.truncated
        || ui.wait.is_some()
    {
        return None;
    }
    let desktop = &ui.nodes.first()?.object_ref.snapshot_id;
    let application = ui.application_token.as_ref()?;
    let mut ids = HashSet::new();
    for (i, node) in ui.nodes.iter().enumerate() {
        let id = node.element_id.as_deref()?;
        if id.is_empty()
            || !ids.insert(id)
            || &node.object_ref.snapshot_id != desktop
            || node.collapsed_children != 0
            || node.parent_index.is_some_and(|parent| parent as usize >= i)
        {
            return None;
        }
    }
    serde_json::to_vec(&(device, desktop, &ui.adapter, application, selection)).ok()
}

#[derive(Default)]
struct Later<'a> {
    scopes: HashSet<Vec<u8>>,
    // Reverse traversal keeps the latest evidence. Observing an instance
    // in or after the reporting batch makes a conflicting end inconclusive.
    ended: HashMap<(&'a str, UiRetirementTarget), bool>,
}

impl<'a> Later<'a> {
    fn reason(
        &mut self,
        device: &'a str,
        targets: Vec<UiRetirementTarget>,
        key: Option<&[u8]>,
        previous: Option<&Replay>,
        replace: bool,
    ) -> Option<UiReceiptReason> {
        use UiReceiptReason::*;
        let mut closed = false;
        let mut exited = false;
        for target in targets {
            let window = target.window.is_some();
            if *self.ended.entry((device, target)).or_insert(false) {
                if window {
                    closed = true;
                } else {
                    exited = true;
                }
            }
        }
        let newer = key.is_some_and(|key| self.scopes.contains(key));
        // Keep committed bytes stable while the original proof survives.
        // An edit can remove that proof; reconsider only the retained prefix.
        match previous {
            Some(Replay::UiReceipt(ProcessExited)) if exited => Some(ProcessExited),
            Some(Replay::UiReceipt(WindowClosed)) if closed => Some(WindowClosed),
            Some(Replay::UiReceipt(Superseded)) if newer => Some(Superseded),
            _ if !replace => None,
            _ if exited => Some(ProcessExited),
            _ if closed => Some(WindowClosed),
            _ if newer => Some(Superseded),
            _ => None,
        }
    }
}

pub(crate) fn select(
    view: &mut ModelContextView,
    template: &ModelRequest,
    policy: &PinnedContextPolicy,
    protection: &ContextProtectionSet,
    refs: &UiReferenceState,
    allow_retirement: bool,
) {
    if !view
        .messages
        .iter()
        .any(|m| name(m) == Some("inspect_desktop_ui"))
    {
        return;
    }
    let Ok(groups) = group_messages_for_policy(&view.messages, policy) else {
        return;
    };
    let locators = template
        .result_locators
        .iter()
        .map(|l| (l.message_id.as_str(), l.call_id.as_str()))
        .collect::<HashMap<_, _>>();
    let has_facts = view.messages.iter().any(|m| !m.ui_retirements.is_empty());
    let mut later = Later::default();
    let active = &mut view.tools.active;
    for g in groups.iter().rev() {
        let batch = &view.messages[g.start..g.end];
        let calls = &batch[0].tool_calls;
        if !calls.iter().any(|call| call.name == "inspect_desktop_ui") {
            continue;
        }
        let replace = allow_retirement
            && !protection.protects_group(batch)
            && replaceable_batch(batch)
            && batch.iter().filter(|m| m.role == ChatRole::Tool).all(|m| {
                active.contains_key(&m.message_id)
                    && m.sent_model_output.as_ref().is_some_and(|s| s.is_frozen())
            });
        let mut keys = Vec::new();
        let mut facts = Vec::new();
        for m in batch
            .iter()
            .filter(|m| name(m) == Some("inspect_desktop_ui"))
        {
            let Some(call) = locators
                .get(m.message_id.as_str())
                .and_then(|id| calls.iter().find(|c| c.id == *id))
            else {
                continue;
            };
            if !eligible(m)
                || m.tool_status != Some(ToolStatus::Completed)
                || m.tool_ok == Some(false)
            {
                continue;
            }
            let Some(device) = device(m) else {
                continue;
            };
            if !m.ui_retirements.is_empty() {
                facts.push((device, &m.ui_retirements));
            }
            let Ok(OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui))) =
                crate::ui_model_output::deserialize(&m.text)
            else {
                continue;
            };
            if ui.nodes.is_empty() || ui.application_token.as_deref().is_none_or(str::is_empty) {
                continue;
            }
            let selection = params(call, refs);
            let key = selection.as_ref().and_then(|p| scope(&ui, p, device));
            let previous = active.get(&m.message_id).map(|d| &d.replay);
            let targets = if has_facts {
                observed_targets(&ui, selection.as_ref())
            } else {
                Vec::new()
            };
            let replay = if let Some(reason) =
                later.reason(device, targets, key.as_deref(), previous, replace)
            {
                Replay::UiReceipt(reason)
            } else if key.is_some() {
                Replay::Observation
            } else {
                Replay::Full
            };
            if previous != Some(&replay)
                && (previous.is_some()
                    || (replay == Replay::Observation && active.len() < ACTIVE_LIMIT))
            {
                active.insert(
                    m.message_id.clone(),
                    Delivery {
                        replay,
                        lines: vec![],
                    },
                );
            }
            if let Some(key) = key
                && active.contains_key(&m.message_id)
            {
                keys.push(key);
            }
        }
        // Parallel results have no reliable order within this group.
        later.scopes.extend(keys);
        for (device, retired) in facts {
            for target in retired {
                later.ended.entry((device, target.clone())).or_insert(true);
            }
        }
    }
}

pub(crate) fn project(m: &mut ChatMessage, mode: &Replay, refs: &UiReferenceState) -> Option<()> {
    if *mode != Replay::Observation {
        return None;
    }
    let alias = refs.message_alias(&m.message_id)?;
    let mut full = serde_json::from_str::<Value>(&m.text).ok()?;
    full.pointer_mut("/ReadContext/DesktopUiInspect")?["observation_message_id"] = alias.into();
    m.replace_identifiers(full.to_string());
    Some(())
}

#[cfg(test)]
pub(crate) mod tests;
