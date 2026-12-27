//! Retire delivered UI trees by root across independent model calls. A new
//! query can replace the replay body without proving complete coverage.
use super::{
    ContextProtectionSet, ModelContextView, PinnedContextPolicy, group_messages_for_policy,
    tool_history::{ACTIVE_LIMIT, Delivery, Replay, UiReceiptReason, eligible, name},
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
        UiRetirementTarget, UiWaitStatus,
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
        if node.object_ref.object_kind != desk_agent_protocol::computer_use::ObjectKind::UiElement {
            return None;
        }
        let id = node.object_ref.token.as_str();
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

// The snapshot on the requested root is its desktop generation. The result
// snapshot, selector and node list can all change between calls.
type Root<'a> = (&'a str, ObjectKind, String, String);

#[derive(Default)]
struct Later<'a> {
    // A retired successor can sustain a committed reason, but cannot justify
    // a new omission without a complete observation still in the request.
    roots: HashMap<Root<'a>, &'a str>,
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
    let companion = if calls.iter().any(|c| c.name == "desktop_capture_screen") {
        Companion::Capture
    } else if calls.len() == 2 && calls.iter().any(|c| c.name == "desktop_inspect_session") {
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
                    Some("desktop_inspect_ui") => {
                        eligible(m) && active.active.contains_key(&m.message_id)
                    }
                    Some("desktop_capture_screen") => matches!(companion, Companion::Capture),
                    Some("desktop_inspect_session") => {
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
    pub original: Replay,
    pub reason: UiReceiptReason,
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
        .any(|m| name(m) == Some("desktop_inspect_ui"))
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
        if !calls.iter().any(|call| call.name == "desktop_inspect_ui") {
            continue;
        }
        let allowed = allow_retirement && !protection.protects_group(batch);
        let companion = if allowed {
            mixed_batch(batch, &view.tools)
        } else {
            None
        };
        let active = &mut view.tools.active;
        let delivered = allowed
            && batch[1..].iter().all(|m| {
                m.tool_status == Some(ToolStatus::Completed)
                    && m.tool_ok != Some(false)
                    && m.sent_model_output.as_ref().is_some_and(|o| o.is_frozen())
            });
        let replace = delivered
            && batch[1..]
                .iter()
                .all(|m| eligible(m) && active.contains_key(&m.message_id));
        let mut roots = Vec::new();
        let mut keys = Vec::new();
        let mut facts = Vec::new();
        for m in batch
            .iter()
            .filter(|m| name(m) == Some("desktop_inspect_ui"))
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
                serde_json::from_str(&m.text)
            else {
                continue;
            };
            let mut selection = params(call, refs);
            let root = selection.as_ref().and_then(|p| {
                let r = p.root.as_ref()?;
                Some((
                    device,
                    r.object_kind,
                    r.snapshot_id.clone(),
                    r.token.clone(),
                ))
            });
            let matched = ui
                .wait
                .as_ref()
                .is_none_or(|w| w.status == UiWaitStatus::Matched);
            let identified = (!ui.nodes.is_empty() || ui.focus_node.is_some())
                && ui
                    .application_token
                    .as_deref()
                    .is_some_and(|a| !a.is_empty());
            if !identified {
                // Catalogs and empty observations can still have a known root.
                selection = None;
            }
            let previous = active.get(&m.message_id).map(|d| &d.replay);
            let overview = selection.as_ref().is_some_and(|p| p.overview);
            let content = overview
                && selection
                    .as_ref()
                    .is_some_and(|p| p.scope == UiInspectScope::Content);
            let targets = if identified && (has_facts || content) {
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
            let original = if key.is_some() {
                Replay::Observation
            } else {
                Replay::Full
            };
            let same_root = root.as_ref().and_then(|r| later.roots.get(r)).copied();
            let reason = later.reason(device, targets, key.as_deref(), previous, replace, mixed);
            // Keep an existing receipt stable when a later query also happens
            // to cover the old selection. Closure evidence takes precedence.
            let requery = delivered && previous.is_some() && same_root.is_some();
            let reason = match reason {
                None if requery => Some(UiReceiptReason::RootRequeried),
                Some(UiReceiptReason::Superseded)
                    if requery
                        && previous == Some(&Replay::UiReceipt(UiReceiptReason::RootRequeried)) =>
                {
                    Some(UiReceiptReason::RootRequeried)
                }
                other => other,
            };
            let replay = reason
                .map(Replay::UiReceipt)
                .unwrap_or_else(|| original.clone());
            if let Some(reason @ (UiReceiptReason::RootRequeried | UiReceiptReason::Superseded)) =
                reason
                && previous != Some(&replay)
            {
                let successor = if reason == UiReceiptReason::RootRequeried {
                    same_root
                } else {
                    key.as_ref()
                        .and_then(|k| later.scopes.get(k))
                        .copied()
                        .flatten()
                };
                if let Some(successor) = successor {
                    changes.push(Replacement {
                        old: m.message_id.clone(),
                        successor: successor.to_owned(),
                        expanded: mixed || overview || reason == UiReceiptReason::RootRequeried,
                        original,
                        reason,
                    });
                }
            }
            if matched
                && matches!(replay, Replay::Observation | Replay::Full)
                && (previous.is_some() || active.len() < ACTIVE_LIMIT)
                && let Some(root) = root
            {
                roots.push((root, m.message_id.as_str()));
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
        for (root, visible) in roots {
            later.roots.entry(root).or_insert(visible);
        }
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
