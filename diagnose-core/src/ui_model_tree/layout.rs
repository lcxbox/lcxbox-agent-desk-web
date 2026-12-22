//! Insert contextual rows only in the final presentation. The persisted
//! match indices are never renumbered, even when focus was not a match.
use super::*;
use desk_agent_protocol::computer_use::{UiContextEdge, UiContextItem as Item};
use std::borrow::Cow;

pub(super) fn rows<'a>(ui: &Value, nodes: &'a [Value]) -> Option<(Cow<'a, [Value]>, Vec<Item>)> {
    let focus = ui.get("focus_node").filter(|n| n.is_object());
    let ancestors = ui["context_ancestors"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if focus.is_none() && ancestors.is_empty() {
        return Some((Cow::Borrowed(nodes), Vec::new()));
    }
    let mut parents = HashMap::new();
    for raw in ui["context_edges"].as_array().into_iter().flatten() {
        let edge: UiContextEdge = serde_json::from_value(raw.clone()).ok()?;
        parents.insert(edge.child, edge.parent);
    }
    for (i, node) in nodes.iter().enumerate() {
        if let Some(p) = parent(node, i) {
            parents
                .entry(Item::Node(i as u32))
                .or_insert(Item::Node(p as u32));
        }
    }

    // Insert the focus branch immediately after its closest matched ancestor.
    // A focus outside all matched branches can precede the first match.
    let mut before = 0;
    let mut at = Item::Focus;
    for _ in 0..=ancestors.len() {
        match parents.get(&at) {
            Some(Item::Node(i)) => {
                before = *i as usize + 1;
                break;
            }
            Some(parent) => at = *parent,
            None => break,
        }
    }
    let mut order = Vec::new();
    let mut displayed: HashMap<Item, usize> = HashMap::new();
    let mut values = Vec::new();
    let mut pending = Vec::new();
    let entries = (0..=nodes.len()).flat_map(|i| {
        [
            (i == before && focus.is_some()).then_some(Item::Focus),
            (i < nodes.len()).then_some(Item::Node(i as u32)),
        ]
        .into_iter()
        .flatten()
    });
    for item in entries {
        let mut cursor = item;
        while !displayed.contains_key(&cursor) {
            pending.push(cursor);
            let Some(&next) = parents.get(&cursor) else {
                break;
            };
            if pending.len() > parents.len() {
                return None;
            }
            cursor = next;
        }
        while let Some(id) = pending.pop() {
            let mut row = match id {
                Item::Node(i) => nodes.get(i as usize)?,
                Item::Ancestor(i) => ancestors.get(i as usize)?,
                Item::Focus => focus?,
            }
            .clone();
            if let Some(p) = parents.get(&id) {
                row["parent_index"] = Value::from(*displayed.get(p)?);
            }
            displayed.insert(id, values.len());
            order.push(id);
            values.push(row);
        }
    }
    Some((Cow::Owned(values), order))
}
