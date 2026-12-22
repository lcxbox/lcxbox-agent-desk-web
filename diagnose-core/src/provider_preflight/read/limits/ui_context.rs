//! Validate optional device-provided display context independently of search hits.
use desk_agent_protocol::computer_use::{
    MAX_ANCESTOR_LABELS, MAX_CONTEXT_ANCESTORS, ObjectKind, UiContextItem, UiInspectOutput,
    UiInspectParams, UiInspectScope,
};
use std::collections::{HashMap, HashSet};

pub(super) fn valid(params: &UiInspectParams, ui: &UiInspectOutput) -> bool {
    let scope = |token: &str| token.starts_with("scope-");
    if ui.nodes.iter().any(|n| {
        scope(&n.object_ref.token)
            || n.element_id.as_deref().is_some_and(scope)
            || n.ancestor_path.len() > MAX_ANCESTOR_LABELS as usize
    }) {
        return false;
    }
    let relations = !ui.context_ancestors.is_empty() || !ui.context_edges.is_empty();
    if ui.focus_node.is_none() && !relations && ui.application_state.is_none() {
        return true;
    }
    if params.wait.is_some()
        || params
            .root
            .as_ref()
            .is_some_and(|r| r.object_kind == ObjectKind::DesktopSession)
        || ui.application_token.as_deref().is_none_or(str::is_empty)
    {
        return false;
    }
    let target = params.query.as_ref().and_then(|q| q.element_id.as_ref());
    if let Some(f) = ui.focus_node.as_deref()
        && (params.element_only
            || target.is_some()
            || params.focused_only
            || !super::exact_node(f, None)
            || scope(&f.object_ref.token)
            || f.focused != Some(true)
            || f.is_protected
            || f.collapsed_children != 0
            || f.application_state.is_some()
            || f.ancestor_path.len() > MAX_ANCESTOR_LABELS as usize
            || ui
                .nodes
                .iter()
                .any(|n| n.focused == Some(true) || n.object_ref.token == f.object_ref.token))
    {
        return false;
    }
    let mut controls = ui
        .nodes
        .iter()
        .chain(ui.focus_node.as_deref())
        .filter(|n| n.object_ref.object_kind == ObjectKind::UiElement);
    let Some(first) = controls.next() else {
        return !relations;
    };
    let snapshot = &first.object_ref.snapshot_id;
    let window = params
        .root
        .as_ref()
        .filter(|r| r.object_kind == ObjectKind::Window);
    if ui.nodes.iter().chain(ui.focus_node.as_deref()).any(|n| {
        n.object_ref.snapshot_id != *snapshot
            || window
                .zip(n.location.window.as_ref())
                .is_some_and(|(w, observed)| w != observed)
    }) {
        return false;
    }
    if !relations {
        return true;
    }
    if params.scope != UiInspectScope::Content
        || !(params.element_only
            || params.focused_only
            || params.query.as_ref().is_some_and(|q| q.has_filters()))
    {
        return false;
    }
    let mut ids = HashSet::new();
    if ui.context_ancestors.iter().any(|a| {
        a.object_ref.object_kind != ObjectKind::UiElement
            || !scope(&a.object_ref.token)
            || a.object_ref.snapshot_id != *snapshot
            || !ids.insert(&a.object_ref.token)
    }) {
        return false;
    }
    valid_edges(ui)
}

fn valid_edges(ui: &UiInspectOutput) -> bool {
    use UiContextItem::*;
    let exists = |item| match item {
        Node(i) => (i as usize) < ui.nodes.len(),
        Ancestor(i) => (i as usize) < ui.context_ancestors.len(),
        Focus => ui.focus_node.is_some(),
    };
    let mut parents = HashMap::new();
    for edge in &ui.context_edges {
        if !exists(edge.child)
            || !exists(edge.parent)
            || matches!((edge.child, edge.parent), (Node(_), Node(_)))
            || parents.insert(edge.child, edge.parent).is_some()
        {
            return false;
        }
    }
    let mut seen = HashSet::new();
    let mut windows = HashMap::new();
    let roots = (0..ui.nodes.len())
        .map(|i| Node(i as u32))
        .chain(ui.focus_node.as_ref().map(|_| Focus));
    for root in roots {
        let mut current = root;
        let mut depth = 0;
        let mut visited = HashSet::new();
        let mut window = None;
        loop {
            if !visited.insert(current) {
                return false;
            }
            let node = match current {
                Ancestor(i) => {
                    depth += 1;
                    if depth > MAX_CONTEXT_ANCESTORS {
                        return false;
                    }
                    if let Some(w) = window
                        && windows.insert(i, w).is_some_and(|previous| previous != w)
                    {
                        return false;
                    }
                    seen.insert(i);
                    None
                }
                Focus => ui.focus_node.as_deref(),
                Node(i) => {
                    if let Node(source) = root
                        && current != root
                        && i >= source
                    {
                        return false;
                    }
                    ui.nodes.get(i as usize)
                }
            };
            if let Some(w) = node.and_then(|n| n.location.window.as_ref())
                && window.replace(w).is_some_and(|prev| prev != w)
            {
                return false;
            }
            if let Some(parent) = parents.get(&current) {
                current = *parent;
            } else if let Some(index) = node.and_then(|n| n.parent_index) {
                if !exists(Node(index)) {
                    return false;
                }
                current = Node(index);
            } else {
                break;
            }
        }
    }
    seen.len() == ui.context_ancestors.len()
}
