//! Final, one-way presentation of a redacted desktop observation.
//! Never use these lines to authorize an action or reconstruct a native object.
use crate::{
    chat::{ChatMessage, ChatRole},
    model_context::tool_history,
    tool_names::INSPECT_DESKTOP_UI,
    ui_references::UiReferenceState,
};
use desk_agent_protocol::computer_use::{
    ComputerUseAdapterKind, UiEnabledState, UiSemanticActionKind,
};
use serde_json::Value;
mod layout;
use std::{collections::HashMap, fmt::Write};

fn quoted(text: &str) -> String {
    let value = serde_json::to_string(text).expect("string");
    if !value.contains(separator) {
        return value;
    }
    let mut result = String::new();
    for c in value.chars() {
        if separator(c) {
            let _ = write!(result, "\\u{:04x}", c as u32);
        } else {
            result.push(c);
        }
    }
    result
}

fn separator(c: char) -> bool {
    matches!(c, '\u{7f}'..='\u{9f}' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn role(raw: &str) -> String {
    // Only abbreviate to native role filters the worker accepts.
    match raw {
        "AXStaticText" => "StaticText".into(),
        "AXButton" => "Button".into(),
        "AXTextField" => "TextField".into(),
        "AXTextField/AXSearchField" => "SearchField".into(),
        "AXRadioButton/AXSegment" => "RadioButton".into(),
        _ if !raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_/-".contains(&b)) =>
        {
            raw.into()
        }
        _ => quoted(raw),
    }
}

fn action_code(action: UiSemanticActionKind) -> char {
    use UiSemanticActionKind::*;
    match action {
        Invoke => 'i',
        Toggle => 't',
        Select => 's',
        SetValue => 'v',
        SetRangeValue => 'n',
        SetExpanded => 'x',
        Scroll => 'r',
        Focus => 'f',
    }
}

fn node_id(node: &Value) -> Option<&str> {
    node["object_ref"]["id"]
        .as_str()
        .or_else(|| node["element_id"].as_str())
}

fn parent(node: &Value, index: usize) -> Option<usize> {
    usize::try_from(node["parent_index"].as_u64()?)
        .ok()
        .filter(|&p| p < index)
}

fn path(node: &Value) -> String {
    node["ancestor_path"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(quoted)
        .collect::<Vec<_>>()
        .join(" / ")
}

fn action_state(node: &Value, adapter: Option<ComputerUseAdapterKind>) -> bool {
    let state: UiEnabledState = node.get("enabled").map_or(UiEnabledState::Enabled, |v| {
        serde_json::from_value(v.clone()).unwrap_or(UiEnabledState::Unknown)
    });
    let element = node_id(node).is_some_and(|id| id.starts_with('e'));
    state
        .check_action(adapter, node["is_protected"] == true, element)
        .is_ok()
}

fn available_actions(
    node: &Value,
    adapter: Option<ComputerUseAdapterKind>,
    refs: Option<&UiReferenceState>,
) -> Vec<UiSemanticActionKind> {
    if !action_state(node, adapter) {
        return Vec::new();
    }
    let mut actions: Vec<UiSemanticActionKind> =
        serde_json::from_value(node["supported_actions"].clone()).unwrap_or_default();
    if let Some(refs) = refs
        && let Some(id) = node_id(node)
    {
        let current = refs.observed_actions(id);
        actions.retain(|kind| current.contains(kind));
    }
    actions
}

fn details(
    node: &Value,
    adapter: Option<ComputerUseAdapterKind>,
    refs: Option<&UiReferenceState>,
    show_bounds: bool,
    shared_window: Option<&str>,
    line: &mut String,
) -> Option<()> {
    if let Some(name) = node["name"].as_str() {
        write!(line, " {}", quoted(name)).ok()?;
    }
    if let Some(state) = node["application_state"].as_str() {
        write!(line, " state={}", quoted(state)).ok()?;
    }
    if let Some(id) = node["native_id"].as_str() {
        write!(line, " id={}", quoted(id)).ok()?;
    }
    match node["enabled"].as_str() {
        Some("disabled") => line.push_str(" disabled"),
        Some("unknown") if node_id(node).is_some_and(|id| id.starts_with('e')) => {
            line.push_str(" enabled=?")
        }
        _ => {}
    }
    for key in ["focused", "selected"] {
        if let Some(value) = node[key].as_bool() {
            write!(line, " {key}{}", if value { "" } else { "=false" }).ok()?;
        }
    }
    if node["focused"] == true && node["is_protected"] != true {
        if let Some(editable) = node["editable"].as_bool() {
            line.push_str(if editable { " editable" } else { " readonly" });
        }
        match node["text_selection"].as_str() {
            Some("caret") => line.push_str(" caret"),
            Some("range") => line.push_str(" text-range"),
            _ => {}
        }
    }
    if let Some(toggle) = node["toggle_state"].as_bool() {
        line.push_str(if toggle { " on" } else { " off" });
    }
    if node["is_protected"] == true {
        line.push_str(" protected");
    } else if let Some(value) = node["value"].as_str()
        && node["name"] != value
        && !(node["role"]
            .as_str()
            .is_some_and(|r| matches!(r, "AXRadioButton/AXSegment" | "AXCheckBox"))
            && matches!(
                (node["toggle_state"].as_bool(), value),
                (Some(true), "1") | (Some(false), "0")
            ))
    {
        write!(line, " value={}", quoted(value)).ok()?;
    }
    if node["is_protected"] != true {
        if let Some(range) = node.get("range")
            && let Ok(range) = serde_json::from_value::<
                desk_agent_protocol::computer_use::UiRangeValue,
            >(range.clone())
        {
            write!(
                line,
                " range={}[{},{}]",
                range.value, range.minimum, range.maximum
            )
            .ok()?;
            if range.read_only {
                line.push_str(" readonly");
            }
            if let Some(small) = range.small_change {
                write!(line, " small={small}").ok()?;
            }
            if let Some(large) = range.large_change {
                write!(line, " large={large}").ok()?;
            }
        }
        if let Some(state @ ("collapsed" | "expanded" | "partially_expanded" | "leaf")) =
            node["expansion"].as_str()
        {
            write!(line, " expansion={state}").ok()?;
        }
    }
    if let Some(count) = node["collapsed_children"].as_u64().filter(|&c| c > 0) {
        write!(line, " collapsed={count}").ok()?;
    }
    let location = &node["location"];
    if let Some(win) = location["window"]["id"].as_str()
        && Some(win) != shared_window
    {
        write!(line, " win={win}").ok()?;
    }
    let codes = available_actions(node, adapter, refs)
        .into_iter()
        .map(action_code)
        .collect::<String>();
    let actions = "itsvrfnx"
        .chars()
        .filter(|&c| codes.contains(c))
        .collect::<String>();
    if !actions.is_empty() {
        write!(line, " +{actions}").ok()?;
    }
    match location["status"].as_str() {
        Some("available")
            if show_bounds
                || node["supported_actions"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "scroll"))
                || node["role"].as_str().is_some_and(|r| r.contains("Scroll")) =>
        {
            let b = &location["bounds"];
            write!(
                line,
                " box={},{},{},{}",
                b["x"].as_i64()?,
                b["y"].as_i64()?,
                b["width"].as_u64()?,
                b["height"].as_u64()?
            )
            .ok()?;
        }
        Some("available") => {}
        Some("hidden") => line.push_str(" loc=hidden"),
        Some("outside_visible_area") => line.push_str(" loc=outside_visible_area"),
        _ => line.push_str(" loc=unavailable"),
    }
    Some(())
}

// Group only leaf labels with identical context and no actionable differences.
fn group_item(node: &Value) -> Option<(&str, &str)> {
    if node["role"] != "AXStaticText"
        || node["location"]["status"] != "unavailable"
        || node["location"].get("window").is_some()
        || node.get("enabled").is_some_and(|v| v != "enabled")
        || node["is_protected"] == true
        || node
            .get("supported_actions")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        || node.get("native_id").is_some()
        || node.get("range").is_some()
        || node.get("expansion").is_some()
        || node.get("toggle_state").is_some()
        || node.get("focused").is_some()
        || node.get("selected").is_some()
        || node.get("application_state").is_some()
        || node.get("collapsed_children").is_some()
        || node["name"].as_str()?.is_empty()
    {
        return None;
    }
    Some((node_id(node)?, node["value"].as_str()?))
}

fn group(nodes: &[Value], start: usize, parents: &[bool]) -> Option<(usize, String)> {
    let node = &nodes[start];
    let name = node["name"].as_str()?;
    parent(node, start)?;
    let mut items = Vec::new();
    for (i, next) in nodes.iter().enumerate().skip(start) {
        if parents[i]
            || next["parent_index"] != node["parent_index"]
            || next["ancestor_path"] != node["ancestor_path"]
            || next["name"] != node["name"]
        {
            break;
        }
        let Some((id, value)) = group_item(next) else {
            break;
        };
        if value == name {
            break;
        }
        items.push(format!("{id}={}", quoted(value)));
    }
    (items.len() >= 3).then(|| {
        (
            items.len(),
            format!(
                "StaticText {} loc=unavailable [{}]",
                quoted(name),
                items.join(",")
            ),
        )
    })
}

fn render(value: &Value, refs: Option<&UiReferenceState>) -> Option<String> {
    let ui = value.pointer("/ReadContext/DesktopUiInspect")?;
    let adapter = serde_json::from_value(ui["adapter"]["kind"].clone()).ok();
    let nodes = ui["nodes"].as_array()?;
    let matches = nodes.len();
    let mut text = String::from("UI");
    if let Some(msg) = ui["observation_message_id"].as_str() {
        write!(text, " {msg}").ok()?;
    }
    let cut = ui["truncated"].as_bool()?;
    write!(text, " n={} cut={}", nodes.len(), u8::from(cut)).ok()?;
    if ui["shown_cut"] == true {
        text.push_str(" shown_cut=1");
    }
    let shared_window = nodes
        .first()
        .and_then(|node| node["location"]["window"]["id"].as_str())
        .filter(|id| {
            (nodes.len() > 1 || ui["focus_node"].is_object())
                && crate::ui_model_output::observed_nodes(ui)
                    .all(|n| n["location"]["window"]["id"].as_str() == Some(*id))
        });
    if let Some(id) = shared_window {
        write!(text, " win={id}").ok()?;
    }
    if let Some(state @ ("foreground" | "background" | "hidden")) = ui["application_state"].as_str()
    {
        write!(text, " app={state}").ok()?;
    }
    let mut focused = crate::ui_model_output::observed_nodes(ui).filter(|n| n["focused"] == true);
    if let Some(node) = focused.next()
        && focused.next().is_none()
        && node["is_protected"] != true
        && let Some(id) = node_id(node)
    {
        write!(text, " focus={id}").ok()?;
    }
    if let Some(wait) = ui.get("wait").filter(|v| !v.is_null()) {
        write!(text, " wait={wait}").ok()?;
    }
    for window in ui["owner_selectable_windows"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let id = window["object_ref"]["id"].as_str().unwrap_or("-");
        write!(text, "\nwindow {id}").ok()?;
        if let Some(title) = window["title"].as_str() {
            write!(text, " {}", quoted(title)).ok()?;
        }
    }
    if !nodes.is_empty()
        && nodes
            .iter()
            .all(|n| n["object_ref"]["kind"] == "application")
    {
        text.push_str(
            "\nApplications only. Query windows under the application ID before capture.",
        );
    }
    if ui["shown_cut"] == true {
        text.push_str("\nDisplay shortened. Narrow root_id or query; absence is unknown.");
    }
    if cut {
        text.push_str("\nIncomplete. Narrow root_id, query or roles; absence is unknown.");
    } else if nodes.is_empty() && ui["shown_cut"] != true {
        text.push_str("\nNo matching nodes in this scope.");
    }

    use desk_agent_protocol::computer_use::UiContextItem;
    let (rows, order) = layout::rows(ui, nodes)?;
    let nodes = rows.as_ref();
    let mut parents = vec![false; nodes.len()];
    let mut occurrences = HashMap::new();
    let identity = |n: &Value| ["role", "name", "ancestor_path"].map(|k| n[k].to_string());
    for (i, node) in nodes.iter().enumerate() {
        if let Some(p) = parent(node, i) {
            parents[p] = true
        }
        if node["location"]["status"] == "available" {
            *occurrences.entry(identity(node)).or_insert(0usize) += 1;
        }
    }
    // Re-open a path instead of inventing children for non-contiguous siblings.
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut previous = None;
    let mut i = 0;
    while i < nodes.len() {
        let node = &nodes[i];
        let parent = parent(node, i);
        let active = parent.and_then(|p| stack.iter().position(|&(k, _)| k == p));
        stack.truncate(active.map_or(0, |p| p + 1));
        let labels = path(node);
        let prefix = if active.is_some() && labels.is_empty() {
            String::new()
        } else if let Some(p) = parent {
            let id = node_id(&nodes[p])
                .map(str::to_owned)
                .unwrap_or_else(|| format!("#{}", p + 1));
            if labels.is_empty() {
                format!("parent {id}")
            } else {
                format!("parent {id} path {labels}")
            }
        } else if labels.is_empty() {
            String::new()
        } else {
            format!("path {labels}")
        };
        if !prefix.is_empty() && previous.as_ref() != Some(&prefix) {
            write!(text, "\n  {prefix}").ok()?;
        }
        let indent = if prefix.is_empty() {
            stack.last().map_or(1, |&(_, level)| level + 1)
        } else {
            2
        };
        write!(text, "\n{}", "  ".repeat(indent)).ok()?;
        previous = Some(prefix);
        if ui["wait"].is_null()
            && let Some((count, row)) = group(nodes, i, &parents)
        {
            text.push_str(&row);
            i += count;
            continue;
        }
        let id = node_id(node).map(str::to_owned).unwrap_or_else(|| {
            if parents[i] {
                format!("#{}", i + 1)
            } else {
                "-".into()
            }
        });
        match order.get(i) {
            Some(UiContextItem::Ancestor(_)) => {
                write!(text, "scope {id} {}", role(node["role"].as_str()?)).ok()?;
                if let Some(name) = node["name"].as_str() {
                    write!(text, " {}", quoted(name)).ok()?;
                }
                stack.push((i, indent));
                i += 1;
                continue;
            }
            Some(UiContextItem::Focus) => text.push_str("focus: "),
            _ => {}
        }
        write!(text, "{id} {}", role(node["role"].as_str()?)).ok()?;
        let ambiguous =
            node["location"]["status"] == "available" && occurrences[&identity(node)] > 1;
        details(
            node,
            adapter,
            refs,
            matches == 1 || ambiguous,
            shared_window,
            &mut text,
        )?;
        if parents[i] {
            stack.push((i, indent));
        }
        i += 1;
    }
    if let Some(notice) = value["input_notice"].as_str() {
        write!(text, "\ninput_notice={}", quoted(notice)).ok()?;
    }
    Some(text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Tree,
    Exact,
    Compression,
}

fn project(message: &ChatMessage, refs: Option<&UiReferenceState>, view: View) -> Option<Value> {
    if message.role != ChatRole::Tool
        || !message.is_tool_evidence()
        || tool_history::name(message) != Some(INSPECT_DESKTOP_UI)
        || message.attachment_read.is_some()
    {
        return None;
    }
    let mut value = serde_json::from_str::<Value>(&message.text).ok()?;
    let ui = value.pointer_mut("/ReadContext/DesktopUiInspect")?;
    // A recognized observation must never fall back to the structured payload.
    if sanitize(ui, refs, &message.message_id, view).is_none() {
        return Some(Value::Null);
    }
    Some(value)
}

fn sanitize(
    ui: &mut Value,
    refs: Option<&UiReferenceState>,
    source: &str,
    view: View,
) -> Option<()> {
    let adapter = serde_json::from_value(ui["adapter"]["kind"].clone()).ok();
    let ui = ui.as_object_mut()?;
    let registered = |id: &Value, prefix: &str| {
        id.as_str()
            .is_some_and(|id| refs.is_some_and(|r| r.observation_alias(id, source, prefix)))
    };
    let check_window = |object: &mut Value, key: &str| {
        if let Some(fields) = object.as_object_mut()
            && fields.get(key).is_some_and(|v| !registered(&v["id"], "w"))
        {
            fields.remove(key);
        }
    };
    if ui
        .get("observation_message_id")
        .is_some_and(|id| id.as_str() != refs.and_then(|r| r.message_alias(source)))
    {
        ui.remove("observation_message_id");
    }
    if let Some(windows) = ui
        .get_mut("owner_selectable_windows")
        .and_then(Value::as_array_mut)
    {
        for w in windows {
            check_window(w, "object_ref");
        }
    }
    ui.get("nodes")?.as_array()?;
    for node in crate::ui_model_output::observed_nodes_mut(ui) {
        let fields = node.as_object_mut()?;
        if !fields.contains_key("enabled")
            || fields.get("enabled").is_some_and(|v| {
                !matches!(
                    v.as_str(),
                    Some("enabled" | "disabled" | "unsupported" | "unknown")
                )
            })
        {
            fields.insert("enabled".into(), "unknown".into());
        }
        if !fields.contains_key("is_protected")
            || fields.get("is_protected").is_some_and(|v| !v.is_boolean())
        {
            fields.insert("is_protected".into(), true.into());
        }
        if let Some(loc) = fields.get_mut("location") {
            check_window(loc, "window");
        }
        if !fields
            .get("element_id")
            .is_some_and(|id| registered(id, "e"))
        {
            fields.remove("element_id");
        }
        if !fields.get("object_ref").is_some_and(|r| {
            let prefix = match r["kind"].as_str() {
                Some("application") => "a",
                Some("window") => "w",
                Some("ui_element") => "e",
                _ => return false,
            };
            registered(&r["id"], prefix)
        }) {
            fields.remove("object_ref");
        }
        if (!fields.contains_key("object_ref") && !fields.contains_key("element_id"))
            || fields.get("is_protected").is_some_and(|v| v == true)
        {
            fields.remove("value");
            fields.remove("editable");
            fields.remove("range");
            fields.remove("expansion");
            fields.remove("text_selection");
        }
        if view != View::Tree {
            let actions = available_actions(node, adapter, refs);
            if actions.is_empty() && view == View::Compression {
                node.as_object_mut()?.remove("supported_actions");
            } else {
                node["supported_actions"] = serde_json::to_value(actions).ok()?;
            }
        }
    }
    // Do not retain orphaned context after aliases or permissions change.
    let lost_focus = ui.get("focus_node").is_some_and(|n| {
        !node_id(n).is_some_and(|id| refs.is_some_and(|r| r.can_show_attached_focus(id)))
            || n["is_protected"] == true
            || n["focused"] != true
    });
    if lost_focus {
        ui.remove("focus_node");
    }
    let lost_scope = ui
        .get("context_ancestors")
        .and_then(Value::as_array)
        .is_some_and(|ancestors| {
            ancestors
                .iter()
                .any(|scope| !registered(&scope["object_ref"]["id"], "e"))
        });
    if lost_focus || lost_scope {
        ui.remove("context_ancestors");
        ui.remove("context_edges");
    }
    Some(())
}

pub(crate) fn compression_nodes(message: &mut ChatMessage, refs: Option<&UiReferenceState>) {
    if let Some(value) = project(message, refs, View::Compression) {
        message.replace_identifiers(value.to_string());
    }
}

pub(crate) fn exact_nodes(message: &mut ChatMessage, refs: Option<&UiReferenceState>) {
    if let Some(value) = project(message, refs, View::Exact) {
        message.replace_identifiers(value.to_string());
    }
}

pub(crate) const UNAVAILABLE: &str = "UI observation unavailable. Inspect the target again.";
const MAX_TREE_BYTES: usize = 32 * 1024;

pub(crate) fn display_truncated(text: &str) -> bool {
    text.lines()
        .find(|line| line.starts_with("UI "))
        .is_some_and(|line| line.split_ascii_whitespace().any(|v| v == "shown_cut=1"))
}

/// History selects from the redacted source, including matches beyond the first display.
pub(crate) fn render_selected(
    value: &Value,
    mut selected: Vec<Value>,
    refs: Option<&UiReferenceState>,
) -> Option<String> {
    let ui = value.pointer("/ReadContext/DesktopUiInspect")?;
    let original = ui["nodes"].as_array()?;
    if selected.len() == original.len() {
        return render(value, refs);
    }
    let mut indices = HashMap::new();
    let mut remaining = original.iter().enumerate();
    for (new, node) in selected.iter_mut().enumerate() {
        let (old, _) = remaining.find(|(_, n)| *n == node)?;
        if let Some(p) = parent(node, old) {
            if let Some(&index) = indices.get(&p) {
                node["parent_index"] = Value::from(index);
            } else {
                node.as_object_mut()?.remove("parent_index");
            }
        }
        indices.insert(old, new);
    }
    let mut value = value.clone();
    let body = value
        .pointer_mut("/ReadContext/DesktopUiInspect")?
        .as_object_mut()?;
    body.insert("nodes".into(), Value::Array(selected));
    for field in [
        "focus_node",
        "context_edges",
        "context_ancestors",
        "owner_selectable_windows",
    ] {
        body.remove(field);
    }
    render(&value, refs)
}

fn aliases(value: &Value) -> std::collections::BTreeSet<String> {
    let ui = &value["ReadContext"]["DesktopUiInspect"];
    let mut ids = std::collections::BTreeSet::new();
    let mut add = |id: Option<&str>| {
        if let Some(id) = id {
            ids.insert(id.to_owned());
        }
    };
    for w in ui["owner_selectable_windows"]
        .as_array()
        .into_iter()
        .flatten()
    {
        add(w["object_ref"]["id"].as_str());
    }
    if let Some((rows, _)) = ui["nodes"]
        .as_array()
        .and_then(|nodes| layout::rows(ui, nodes))
    {
        for n in rows.iter() {
            add(node_id(n));
            add(n["location"]["window"]["id"].as_str());
        }
    }
    ids
}

/// Retain whole rows, including their paths. Render the actual UTF-8 representation
/// because quoting, grouping and the number of aliases all affect its size.
fn bounded(value: &mut Value, refs: Option<&UiReferenceState>, limit: usize) -> Option<String> {
    let full = render(value, refs)?;
    if full.len() <= limit {
        return Some(full);
    }
    let body = value.pointer_mut("/ReadContext/DesktopUiInspect")?;
    body["shown_cut"] = true.into();
    let Value::Array(nodes) = body["nodes"].take() else {
        return None;
    };
    let windows = match body.as_object_mut()?.remove("owner_selectable_windows") {
        Some(Value::Array(windows)) => windows,
        _ => Vec::new(),
    };
    let edges = body.as_object_mut()?.remove("context_edges");
    let mut candidate = |n: usize, w: usize| {
        let body = &mut value["ReadContext"]["DesktopUiInspect"];
        body["nodes"] = Value::Array(nodes[..n].to_vec());
        body["owner_selectable_windows"] = Value::Array(windows[..w].to_vec());
        if let Some(edges) = edges.as_ref().and_then(Value::as_array) {
            body["context_edges"] = Value::Array(
                edges
                    .iter()
                    .filter(|e| {
                        ["child", "parent"]
                            .iter()
                            .all(|k| e[*k]["node"].as_u64().is_none_or(|i| i < n as u64))
                    })
                    .cloned()
                    .collect(),
            );
        }
        render(value, refs).filter(|s| s.len() <= limit)
    };
    // Preserve the main query first. Window-only queries still retain their window list.
    let count = |total: usize, fits: &mut dyn FnMut(usize) -> bool| {
        let (mut lo, mut hi) = (0, total);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };
    let n = count(nodes.len(), &mut |n| candidate(n, 0).is_some());
    let w = count(windows.len(), &mut |w| candidate(n, w).is_some());
    candidate(n, w)
}

pub(crate) fn format(message: &mut ChatMessage, refs: Option<&UiReferenceState>) -> bool {
    format_with_visibility(message, refs, None)
}

pub(crate) fn format_with_visibility(
    message: &mut ChatMessage,
    refs: Option<&UiReferenceState>,
    visible: Option<&mut std::collections::BTreeSet<String>>,
) -> bool {
    let Some(mut value) = project(message, refs, View::Tree) else {
        return false;
    };
    let prefix = refs
        .and_then(|r| r.evidence_alias(message))
        .map_or(0, |id| "[evidence_ref=]\n".len() + id.len());
    let text = bounded(&mut value, refs, MAX_TREE_BYTES.saturating_sub(prefix));
    if let Some(visible) = visible
        && text.is_some()
    {
        visible.extend(aliases(&value));
    }
    message.replace_identifiers(text.unwrap_or_else(|| UNAVAILABLE.into()));
    true
}

#[cfg(test)]
mod tests;
