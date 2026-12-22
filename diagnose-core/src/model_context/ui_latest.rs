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
    computer_use::{
        ComputerUseAdapterKind, ObjectKind, UiInspectOutput, UiInspectParams, UiInspectScope,
        UiRetirementTarget,
    },
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn scope(
    ui: &UiInspectOutput,
    mut selection: UiInspectParams,
    device: &str,
    targets: &[UiRetirementTarget],
) -> Option<Vec<u8>> {
    if selection.root.is_none()
        || selection.focused_only
        || selection.element_only
        || (selection.overview
            && (selection.root.as_ref()?.object_kind != ObjectKind::Window
                || ui.adapter.kind != ComputerUseAdapterKind::MacosAccessibility
                || ui.adapter.version != crate::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION))
        || selection.wait.is_some()
        || ui.truncated
        || ui.wait.is_some()
    {
        return None;
    }
    let content = selection.overview && selection.scope == UiInspectScope::Content;
    if content && !targets.iter().any(|t| t.window.is_some()) {
        return None;
    }
    let desktop = &ui
        .nodes
        .first()
        .or(ui.focus_node.as_deref())?
        .object_ref
        .snapshot_id;
    let application = ui.application_token.as_ref()?;
    let mut ids = HashSet::new();
    for (i, node) in ui.nodes.iter().enumerate() {
        let id = node.element_id.as_deref()?;
        if id.is_empty()
            || !ids.insert(id)
            || &node.object_ref.snapshot_id != desktop
            || node
                .parent_index
                .is_some_and(|p| p as usize >= i || ui.nodes[p as usize].collapsed_children != 0)
        {
            return None;
        }
        // AX folds non-root collections in place and appends optional subroles.
        if node.collapsed_children != 0
            && (!content
                || node.parent_index.is_none()
                || !matches!(
                    node.role.split('/').next(),
                    Some("AXGrid" | "AXOutline" | "AXTable")
                ))
        {
            return None;
        }
    }
    if content {
        // Only a complete traversal makes the bounds irrelevant. This selector
        // is reconstructed for comparison and never used to execute a call.
        selection.max_depth = 0;
        selection.max_nodes = 0;
    }
    serde_json::to_vec(&(device, desktop, &ui.adapter, application, selection)).ok()
}

#[derive(Default)]
struct Later<'a> {
    // A retired successor can sustain a committed reason, but cannot justify
    // a new omission without a complete observation still in the request.
    scopes: HashMap<Vec<u8>, Option<&'a str>>,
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
        mixed: bool,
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
        let newer = key.and_then(|key| self.scopes.get(key));
        // Keep committed bytes stable while the original proof survives.
        // An edit can remove that proof; reconsider only the retained prefix.
        match previous {
            Some(Replay::UiReceipt(ProcessExited)) if exited => Some(ProcessExited),
            Some(Replay::UiReceipt(WindowClosed)) if closed => Some(WindowClosed),
            Some(Replay::UiReceipt(Superseded)) if newer.is_some() => Some(Superseded),
            _ if replace && exited => Some(ProcessExited),
            _ if replace && closed => Some(WindowClosed),
            _ if (replace || mixed) && newer.is_some_and(Option::is_some) => Some(Superseded),
            _ => None,
        }
    }
}

enum Companion {
    Capture,
    DesktopSession,
}

fn mixed_batch(
    batch: &[ChatMessage],
    active: &super::tool_history::ToolHistory,
) -> Option<Companion> {
    let calls = &batch[0].tool_calls;
    let companion = if calls.iter().any(|c| c.name == "read_current_screen") {
        Companion::Capture
    } else if calls.len() == 2 && calls.iter().any(|c| c.name == "inspect_desktop_session") {
        let [_, first, second] = batch else {
            return None;
        };
        let source = device(first)?;
        if source.is_empty() || source != device(second)? {
            return None;
        }
        Companion::DesktopSession
    } else {
        return None;
    };
    (batch.len() == calls.len() + 1
        && batch[1..].iter().all(|m| {
            m.role == ChatRole::Tool
                && m.tool_status == Some(ToolStatus::Completed)
                && m.tool_ok != Some(false)
                && m.background_task_id.is_none()
                && m.attachment_read.is_none()
                && m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
                && calls.iter().any(|c| {
                    Some(&c.id) == m.tool_call_id.as_ref() && Some(c.name.as_str()) == name(m)
                })
                && match name(m) {
                    Some("inspect_desktop_ui") => {
                        eligible(m) && active.active.contains_key(&m.message_id)
                    }
                    Some("read_current_screen") => matches!(companion, Companion::Capture),
                    Some("inspect_desktop_session") => {
                        matches!(companion, Companion::DesktopSession)
                            && matches!(
                                serde_json::from_str(&m.text),
                                Ok(OperationOutput::ReadContext(ReadContextOutput::DesktopSessionInspect(s)))
                                    if s.display_list_error.is_none()
                            )
                    }
                    _ => false,
                }
        }))
        .then_some(companion)
}

pub(crate) struct Replacement {
    pub old: String,
    pub successor: String,
    pub expanded: bool,
}

pub(crate) fn select(
    view: &mut ModelContextView,
    template: &ModelRequest,
    policy: &PinnedContextPolicy,
    protection: &ContextProtectionSet,
    refs: &UiReferenceState,
    allow_retirement: bool,
) -> Vec<Replacement> {
    let mut changes = Vec::new();
    if !view
        .messages
        .iter()
        .any(|m| name(m) == Some("inspect_desktop_ui"))
    {
        return changes;
    }
    let Ok(groups) = group_messages_for_policy(&view.messages, policy) else {
        return changes;
    };
    let locators = template
        .result_locators
        .iter()
        .map(|l| (l.message_id.as_str(), l.call_id.as_str()))
        .collect::<HashMap<_, _>>();
    let has_facts = view.messages.iter().any(|m| !m.ui_retirements.is_empty());
    let mut later = Later::default();

    for g in groups.iter().rev() {
        let batch = &view.messages[g.start..g.end];
        let calls = &batch[0].tool_calls;
        if !calls.iter().any(|call| call.name == "inspect_desktop_ui") {
            continue;
        }
        let allowed = allow_retirement && !protection.protects_group(batch);
        let companion = if allowed {
            mixed_batch(batch, &view.tools)
        } else {
            None
        };
        let active = &mut view.tools.active;
        let replace = allowed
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
            if (ui.nodes.is_empty() && ui.focus_node.is_none())
                || ui.application_token.as_deref().is_none_or(str::is_empty)
            {
                continue;
            }
            let selection = params(call, refs);
            let previous = active.get(&m.message_id).map(|d| &d.replay);
            let overview = selection.as_ref().is_some_and(|p| p.overview);
            let content = overview
                && selection
                    .as_ref()
                    .is_some_and(|p| p.scope == UiInspectScope::Content);
            let targets = if has_facts || content {
                observed_targets(&ui, selection.as_ref())
            } else {
                Vec::new()
            };
            let key = selection.and_then(|p| scope(&ui, p, device, &targets));
            let mixed = match companion {
                Some(Companion::Capture) => true,
                Some(Companion::DesktopSession) => content && key.is_some(),
                None => false,
            };
            let replay = if let Some(reason) =
                later.reason(device, targets, key.as_deref(), previous, replace, mixed)
            {
                Replay::UiReceipt(reason)
            } else if key.is_some() {
                Replay::Observation
            } else {
                Replay::Full
            };
            if replay == Replay::UiReceipt(UiReceiptReason::Superseded)
                && previous != Some(&replay)
                && let Some(Some(successor)) = key.as_ref().and_then(|k| later.scopes.get(k))
            {
                changes.push(Replacement {
                    old: m.message_id.clone(),
                    successor: (*successor).to_owned(),
                    expanded: mixed || overview,
                });
            }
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
                let visible = active[&m.message_id].replay == Replay::Observation;
                keys.push((key, visible.then_some(m.message_id.as_str())));
            }
        }
        // Parallel results have no reliable order within this group.
        for (key, visible) in keys {
            let value = later.scopes.entry(key).or_default();
            if value.is_none() {
                *value = visible;
            }
        }
        for (device, retired) in facts {
            for target in retired {
                later.ended.entry((device, target.clone())).or_insert(true);
            }
        }
    }
    changes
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
