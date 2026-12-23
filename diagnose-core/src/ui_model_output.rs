//! Traversal shared by structured observation consumers.
use serde_json::Value;

pub(crate) fn observed_nodes(ui: &Value) -> impl Iterator<Item = &Value> {
    ui["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(ui.get("focus_node").filter(|n| n.is_object()))
}

pub(crate) fn observed_nodes_mut(
    ui: &mut serde_json::Map<String, Value>,
) -> impl Iterator<Item = &mut Value> {
    ui.iter_mut().flat_map(|(key, value)| match key.as_str() {
        "nodes" => value
            .as_array_mut()
            .map_or_else(Default::default, Vec::as_mut_slice),
        "focus_node" if value.is_object() => std::slice::from_mut(value),
        _ => &mut [][..],
    })
}
