//! Compact model-only UI receipts. Native and controller wire references stay intact.

use desk_agent_protocol::{OperationOutput, ReadContextOutput};
use serde_json::{Value, json};

pub(crate) fn node_defaults() -> Value {
    json!({"enabled":"enabled","is_protected":false})
}

pub(crate) fn compact_node(fields: &mut serde_json::Map<String, Value>) {
    // A malformed node must never inherit the defaults when compacted a second time.
    fields.entry("enabled").or_insert(json!("unknown"));
    fields.entry("is_protected").or_insert(json!(true));
    fields.retain(|key, value| match key.as_str() {
        "enabled" => value != "enabled",
        "is_protected" => value != false,
        "supported_actions" => !value.as_array().is_some_and(Vec::is_empty),
        _ => !value.is_null(),
    });
}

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

pub fn serialize(output: &OperationOutput) -> Result<String, serde_json::Error> {
    let OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(ui)) = output else {
        return serde_json::to_string(output);
    };
    let mut value = serde_json::to_value(output)?;
    add_window_discovery_hint(&mut value);
    let body = &mut value["ReadContext"]["DesktopUiInspect"];
    if ui.nodes.is_empty() {
        body["search_hint"] = json!(
            "No match. On a DesktopSession root, this searched running application names only: if truncated=false and app-name queries miss, launch the app via an authorized tool rather than increasing UI depth. A truncated listing or read error does not prove absence; on app/window/control roots, narrow to the target window/dialog and retry specific labels or native_id before allow_unfiltered=true."
        );
    }
    if ui.truncated {
        body["truncation_hint"] = json!(
            "Bounded UI tree is incomplete; do not infer absence or unsupported capability. Narrow root_id to the relevant dialog/container or target window, query specific labels/native_id, then raise max_depth/max_nodes/max_bytes or inspect an authorized window screenshot."
        );
    }
    if let Some(first) = ui.nodes.first().or(ui.focus_node.as_deref()) {
        let defaults = json!({
            "snapshot_id": first.object_ref.snapshot_id,
            "object_kind": first.object_ref.object_kind,
            "expires_at": first.object_ref.expires_at,
        });
        body["reference_defaults"] = defaults.clone();
        body["element_id_is_reference_token"] = json!(true);
        body["node_defaults"] = crate::ui_model_output::node_defaults();
        for node in observed_nodes_mut(body.as_object_mut().expect("serialized UI result")) {
            let element_id = node.get("element_id").cloned();
            let reference = node["object_ref"]
                .as_object_mut()
                .expect("serialized reference");
            if element_id
                .as_ref()
                .is_some_and(|id| reference.get("token") == Some(id))
            {
                reference.remove("token");
            }
            for key in ["snapshot_id", "object_kind", "expires_at"] {
                if reference.get(key) == defaults.get(key) {
                    reference.remove(key);
                }
            }
            let fields = node.as_object_mut().expect("serialized UI node");
            compact_node(fields);
        }
        compact_model_windows(&mut value);
    }
    serde_json::to_string(&value)
}

/// Lift shared non-null `location.window` into `window_defaults` only when every node
/// (at least 2) shares the exact same window reference; otherwise keep per-node fields intact.
pub(crate) fn compact_model_windows(value: &mut Value) {
    let Some(body) = value
        .pointer_mut("/ReadContext/DesktopUiInspect")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if body.contains_key("window_defaults") {
        return;
    }
    let Some(nodes) = body.get("nodes").and_then(Value::as_array) else {
        return;
    };
    if nodes.is_empty() || (nodes.len() == 1 && !body.contains_key("focus_node")) {
        return;
    }
    let Some(shared_window) = nodes[0]
        .get("location")
        .and_then(|loc| loc.get("window"))
        .filter(|window| !window.is_null())
        .cloned()
    else {
        return;
    };
    if !nodes.iter().chain(body.get("focus_node")).all(|node| {
        node.get("location")
            .and_then(|loc| loc.get("window"))
            .is_some_and(|window| window == &shared_window)
    }) {
        return;
    }
    for node in observed_nodes_mut(body) {
        if let Some(loc) = node.get_mut("location").and_then(Value::as_object_mut) {
            loc.remove("window");
        }
    }
    body.insert("window_defaults".into(), shared_window);
}

/// Apply after reference expansion, before projecting IDs for the model.
pub(crate) fn add_window_discovery_hint(value: &mut Value) {
    let Some(body) = value
        .pointer_mut("/ReadContext/DesktopUiInspect")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if body
        .get("owner_selectable_windows")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        body.remove("owner_selectable_windows");
    }
    let applications_only = body
        .get("nodes")
        .and_then(Value::as_array)
        .is_some_and(|nodes| {
            !nodes.is_empty()
                && nodes.iter().all(|node| {
                    node.pointer("/object_ref/object_kind").or_else(|| {
                        body.get("reference_defaults")
                            .and_then(|defaults| defaults.get("object_kind"))
                    }) == Some(&json!("application"))
                })
        });
    if applications_only {
        body.insert("window_discovery_hint".into(), json!(
            "Application catalog only; windows have not been queried. Query windows via inspect_desktop_ui(root_id=application id, query=\"窗口|window\"), then pass owner_selectable_windows[].object_ref.id as window_id (not the application ID)."
        ));
    }
}

/// Expand only the model representation for existing typed validators.
pub fn deserialize(text: &str) -> Result<OperationOutput, serde_json::Error> {
    let mut value: Value = serde_json::from_str(text)?;
    expand_value(&mut value);
    serde_json::from_value(value)
}

/// Resolve aliases without undoing compact node fields for model delivery.
pub(crate) fn expand_reference_ids(value: &mut Value) {
    if let Some(body) = value
        .pointer_mut("/ReadContext/DesktopUiInspect")
        .and_then(Value::as_object_mut)
    {
        let stable_token = body.remove("element_id_is_reference_token") == Some(json!(true));
        if let Some(window_default) = body.remove("window_defaults") {
            for node in observed_nodes_mut(body) {
                if let Some(location) = node.get_mut("location").and_then(Value::as_object_mut) {
                    location
                        .entry("window")
                        .or_insert_with(|| window_default.clone());
                }
            }
        }
        if let Some(defaults) = body.remove("reference_defaults")
            && let Some(base) = defaults.as_object()
        {
            for node in observed_nodes_mut(body) {
                let element_id = node.get("element_id").cloned();
                if let Some(reference) = node.get_mut("object_ref").and_then(Value::as_object_mut) {
                    if stable_token && let Some(id) = element_id {
                        reference.entry("token").or_insert(id);
                    }
                    for (key, value) in base {
                        reference.entry(key.clone()).or_insert(value.clone());
                    }
                }
            }
        }
    }
}

/// Typed readers and exact history need node defaults even without reference defaults.
pub(crate) fn expand_references(value: &mut Value) {
    expand_reference_ids(value);
    if let Some(body) = value
        .pointer_mut("/ReadContext/DesktopUiInspect")
        .and_then(Value::as_object_mut)
        && let Some(header) = body.remove("node_defaults")
    {
        for fields in observed_nodes_mut(body).filter_map(Value::as_object_mut) {
            if header["enabled"] == "enabled" {
                fields.entry("enabled").or_insert(json!("enabled"));
            }
            if header["is_protected"] == false {
                fields.entry("is_protected").or_insert(json!(false));
            }
            fields.entry("supported_actions").or_insert(json!([]));
        }
    }
}

/// Restore internal reference defaults and strip model-only hints for typed decoding.
pub fn expand_value(value: &mut Value) {
    if let Some(body) = value
        .pointer_mut("/ReadContext/DesktopUiInspect")
        .and_then(Value::as_object_mut)
    {
        body.remove("truncation_hint");
        body.remove("search_hint");
        body.remove("window_discovery_hint");
    }
    expand_references(value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::computer_use::*;

    #[test]
    fn window_receipts_keep_capture_ids_and_do_not_claim_catalog_results() {
        let windows = json!([{"object_ref":{"token":"window-1","object_kind":"window"}}]);
        let mut value = json!({"ReadContext":{"DesktopUiInspect":{
            "nodes":[{"object_ref":{"object_kind":"ui_element"}}],
            "owner_selectable_windows":windows.clone()
        }}});
        add_window_discovery_hint(&mut value);
        let body = &value["ReadContext"]["DesktopUiInspect"];
        assert_eq!(body["owner_selectable_windows"], windows);
        assert!(body.get("window_discovery_hint").is_none());
    }

    #[test]
    fn application_catalog_retains_state_without_search_match_indices() {
        for state in [
            ApplicationState::Foreground,
            ApplicationState::Background,
            ApplicationState::Hidden,
        ] {
            let output = OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(
                UiInspectOutput {
                    retirements: vec![],
                    application_token: None,
                    wait: None,
                    snapshot_id: "catalog".into(),
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: "test".into(),
                    },
                    nodes: vec![UiNodeProjection {
                        location: Default::default(),
                        application_state: Some(state),
                        element_id: None,
                        collapsed_children: 0,
                        ancestor_path: vec![],
                        native_id: None,
                        object_ref: ObjectRef {
                            token: "app".into(),
                            snapshot_id: "identity".into(),
                            object_kind: ObjectKind::Application,
                            expires_at: String::new(),
                        },
                        parent_index: None,
                        role: "application".into(),
                        name: Some("Calendar".into()),
                        value: None,
                        is_protected: false,
                        focused: None,
                        selected: None,
                        text_selection: None,
                        editable: None,
                        toggle_state: None,
                        enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                        supported_actions: vec![],
                    }],
                    application_state: None,
                    focus_node: None,
                    context_ancestors: Vec::new(),
                    context_edges: Vec::new(),
                    owner_selectable_windows: vec![],
                    truncated: false,
                },
            ));
            let encoded = serialize(&output).unwrap();
            assert!(!encoded.contains("matched_queries"));
            assert!(!encoded.contains("\"owner_selectable_windows\":"));
            assert!(encoded.contains("query="));
            assert!(!encoded.contains("queries="));
            let mut projected = serde_json::from_str(&encoded).unwrap();
            expand_value(&mut projected);
            add_window_discovery_hint(&mut projected);
            assert!(
                projected["ReadContext"]["DesktopUiInspect"]["window_discovery_hint"]
                    .as_str()
                    .unwrap()
                    .contains("windows have not been queried")
            );
            let value: Value = serde_json::from_str(&encoded).unwrap();
            assert_eq!(
                value["ReadContext"]["DesktopUiInspect"]["nodes"][0]["application_state"],
                serde_json::to_value(state).unwrap()
            );
            assert_eq!(deserialize(&encoded).unwrap(), output);
        }
    }

    #[test]
    fn empty_search_guidance_distinguishes_app_discovery_from_control_search() {
        for truncated in [false, true] {
            let output = OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(
                UiInspectOutput {
                    retirements: vec![],
                    application_token: None,
                    wait: None,
                    snapshot_id: "snapshot".into(),
                    adapter: ComputerUseAdapterRef {
                        kind: ComputerUseAdapterKind::MacosAccessibility,
                        version: "test".into(),
                    },
                    nodes: vec![],
                    application_state: None,
                    focus_node: None,
                    context_ancestors: Vec::new(),
                    context_edges: Vec::new(),
                    owner_selectable_windows: vec![],
                    truncated,
                },
            ));
            let encoded = serialize(&output).unwrap();
            assert!(encoded.contains("running application names only"));
            assert!(encoded.contains("truncated=false"));
            assert!(encoded.contains("A truncated listing or read error does not prove absence"));
            assert_eq!(deserialize(&encoded).unwrap(), output);
        }
    }

    #[test]
    fn compact_defaults_are_independent_of_reference_defaults() {
        for defaults in [
            json!({"enabled":"enabled","is_protected":false}),
            json!({}),
            json!({"enabled":true}),
        ] {
            let mut value = json!({"ReadContext":{"DesktopUiInspect":{"node_defaults":defaults,"nodes":[{},{"enabled":"unknown"},{"enabled":"unsupported"}]}}});
            expand_references(&mut value);
            let nodes = &value["ReadContext"]["DesktopUiInspect"]["nodes"];
            assert_eq!(
                nodes[0]["enabled"] == "enabled",
                defaults["enabled"] == "enabled"
            );
            assert_eq!(nodes[1]["enabled"], "unknown");
            assert_eq!(nodes[2]["enabled"], "unsupported");
        }
    }

    #[test]
    fn compact_receipt_preserves_exact_references_and_non_default_states() {
        let nodes = (0..100)
            .map(|i| UiNodeProjection {
                location: Default::default(),
                application_state: None,
                element_id: (i % 2 == 0).then(|| format!("opaque-token-{i}")),
                collapsed_children: 0,
                ancestor_path: vec![],
                native_id: None,
                object_ref: ObjectRef {
                    token: format!("opaque-token-{i}"),
                    snapshot_id: "snapshot".into(),
                    object_kind: ObjectKind::UiElement,
                    expires_at: if i == 99 {
                        "2026-09-09T01:00:01Z"
                    } else {
                        "2026-09-09T01:00:00Z"
                    }
                    .into(),
                },
                parent_index: (i > 0).then_some(0),
                role: "AXButton".into(),
                name: Some(i.to_string()),
                value: None,
                is_protected: i == 99,
                enabled: match i {
                    98 => UiEnabledState::Unknown,
                    97 => UiEnabledState::Unsupported,
                    _ => UiEnabledState::from_bool(i != 99),
                },
                focused: None,
                selected: None,
                text_selection: None,
                editable: None,
                toggle_state: (i == 97).then_some(false),
                supported_actions: vec![],
            })
            .collect();
        let output =
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                retirements: vec![],
                application_token: None,
                wait: None,
                snapshot_id: "snapshot".into(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "test".into(),
                },
                nodes,
                application_state: None,
                focus_node: None,
                context_ancestors: Vec::new(),
                context_edges: Vec::new(),
                owner_selectable_windows: vec![],
                truncated: false,
            }));
        let raw = serde_json::to_value(&output).unwrap();
        let encoded = serialize(&output).unwrap();
        assert_eq!(deserialize(&encoded).unwrap(), output);
        let compact: Value = serde_json::from_str(&encoded).unwrap();
        let body = &compact["ReadContext"]["DesktopUiInspect"];
        for (i, node) in body["nodes"].as_array().unwrap().iter().enumerate() {
            let mut reference = body["reference_defaults"].as_object().unwrap().clone();
            reference.extend(node["object_ref"].as_object().unwrap().clone());
            if let Some(id) = node.get("element_id") {
                assert!(node["object_ref"].get("token").is_none());
                reference.insert("token".into(), id.clone());
            }
            assert_eq!(
                Value::Object(reference),
                raw["ReadContext"]["DesktopUiInspect"]["nodes"][i]["object_ref"]
            );
        }
        assert_eq!(body["nodes"][99]["enabled"], "disabled");
        assert_eq!(body["nodes"][98]["enabled"], "unknown");
        assert_eq!(body["nodes"][97]["enabled"], "unsupported");
        assert_eq!(body["nodes"][97]["toggle_state"], false);
        assert_eq!(body["nodes"][99]["is_protected"], true);
        assert!(encoded.len() < serde_json::to_string(&output).unwrap().len() * 2 / 3);
    }

    #[test]
    fn tightened_hints_respect_byte_budgets_avoid_wait_and_strip_on_expand() {
        let empty_truncated =
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                retirements: vec![],
                application_token: None,
                wait: None,
                snapshot_id: "snapshot".into(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "test".into(),
                },
                nodes: vec![],
                application_state: None,
                focus_node: None,
                context_ancestors: Vec::new(),
                context_edges: Vec::new(),
                owner_selectable_windows: vec![],
                truncated: true,
            }));
        let encoded = serialize(&empty_truncated).unwrap();
        let mut parsed: Value = serde_json::from_str(&encoded).unwrap();
        let body = &parsed["ReadContext"]["DesktopUiInspect"];
        let search_hint = body["search_hint"].as_str().unwrap();
        let truncation_hint = body["truncation_hint"].as_str().unwrap();
        assert!(
            search_hint.len() < 420,
            "search_hint len={}",
            search_hint.len()
        );
        assert!(
            truncation_hint.len() < 300,
            "truncation_hint len={}",
            truncation_hint.len()
        );
        assert!(!search_hint.contains("wait"));
        assert!(!truncation_hint.contains("wait"));

        let catalog =
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                retirements: vec![],
                application_token: None,
                wait: None,
                snapshot_id: "catalog".into(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "test".into(),
                },
                nodes: vec![UiNodeProjection {
                    location: Default::default(),
                    application_state: Some(ApplicationState::Foreground),
                    element_id: None,
                    collapsed_children: 0,
                    ancestor_path: vec![],
                    native_id: None,
                    object_ref: ObjectRef {
                        token: "app-token".into(),
                        snapshot_id: "identity".into(),
                        object_kind: ObjectKind::Application,
                        expires_at: String::new(),
                    },
                    parent_index: None,
                    role: "application".into(),
                    name: Some("Notes".into()),
                    value: None,
                    is_protected: false,
                    focused: None,
                    selected: None,
                    text_selection: None,
                    editable: None,
                    toggle_state: None,
                    enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
                    supported_actions: vec![],
                }],
                application_state: None,
                focus_node: None,
                context_ancestors: Vec::new(),
                context_edges: Vec::new(),
                owner_selectable_windows: vec![],
                truncated: false,
            }));
        let cat_encoded = serialize(&catalog).unwrap();
        let mut cat_parsed: Value = serde_json::from_str(&cat_encoded).unwrap();
        let window_hint = cat_parsed["ReadContext"]["DesktopUiInspect"]["window_discovery_hint"]
            .as_str()
            .unwrap();
        assert!(
            window_hint.len() < 280,
            "window_discovery_hint len={}",
            window_hint.len()
        );
        assert!(!window_hint.contains("wait"));

        expand_value(&mut parsed);
        assert!(
            parsed["ReadContext"]["DesktopUiInspect"]
                .get("search_hint")
                .is_none()
        );
        assert!(
            parsed["ReadContext"]["DesktopUiInspect"]
                .get("truncation_hint")
                .is_none()
        );
        expand_value(&mut cat_parsed);
        assert!(
            cat_parsed["ReadContext"]["DesktopUiInspect"]
                .get("window_discovery_hint")
                .is_none()
        );
    }

    #[test]
    fn window_defaults_is_strictly_lossless_across_single_mixed_and_missing_windows() {
        let win = |token: &str| ObjectRef {
            token: token.into(),
            snapshot_id: "snap".into(),
            object_kind: ObjectKind::Window,
            expires_at: String::new(),
        };
        let make_node = |index: usize, window: Option<ObjectRef>| UiNodeProjection {
            location: UiNodeLocation {
                status: if window.is_some() {
                    UiLocationStatus::Available
                } else {
                    UiLocationStatus::Unavailable
                },
                window,
                bounds: None,
            },
            application_state: None,
            element_id: Some(format!("el-{index}")),
            collapsed_children: 0,
            ancestor_path: vec![],
            native_id: None,
            object_ref: ObjectRef {
                token: format!("el-{index}"),
                snapshot_id: "snap".into(),
                object_kind: ObjectKind::UiElement,
                expires_at: String::new(),
            },
            parent_index: (index > 0).then_some(0),
            role: "AXButton".into(),
            name: Some(format!("B{index}")),
            value: None,
            is_protected: false,
            enabled: desk_agent_protocol::computer_use::UiEnabledState::Enabled,
            focused: None,
            selected: None,
            text_selection: None,
            editable: None,
            toggle_state: None,
            supported_actions: vec![],
        };
        let wrap = |nodes: Vec<UiNodeProjection>| {
            OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(UiInspectOutput {
                retirements: vec![],
                application_token: None,
                wait: None,
                snapshot_id: "snap".into(),
                adapter: ComputerUseAdapterRef {
                    kind: ComputerUseAdapterKind::MacosAccessibility,
                    version: "test".into(),
                },
                nodes,
                application_state: None,
                focus_node: None,
                context_ancestors: Vec::new(),
                context_edges: Vec::new(),
                owner_selectable_windows: vec![],
                truncated: false,
            }))
        };

        // Homogeneous window across >= 2 nodes extracts window_defaults losslessly.
        let single_win = wrap(vec![
            make_node(0, Some(win("w1"))),
            make_node(1, Some(win("w1"))),
        ]);
        let single_encoded = serialize(&single_win).unwrap();
        let single_json: Value = serde_json::from_str(&single_encoded).unwrap();
        assert_eq!(
            single_json["ReadContext"]["DesktopUiInspect"]["window_defaults"]["token"],
            "w1"
        );
        assert!(
            single_json["ReadContext"]["DesktopUiInspect"]["nodes"][0]["location"]
                .get("window")
                .is_none()
        );
        assert_eq!(deserialize(&single_encoded).unwrap(), single_win);

        // Mixed windows or any node with window=None forbid extracting window_defaults.
        for nodes in [
            vec![make_node(0, Some(win("w1"))), make_node(1, Some(win("w2")))],
            vec![make_node(0, Some(win("w1"))), make_node(1, None)],
        ] {
            let output = wrap(nodes);
            let encoded = serialize(&output).unwrap();
            let parsed: Value = serde_json::from_str(&encoded).unwrap();
            assert!(
                parsed["ReadContext"]["DesktopUiInspect"]
                    .get("window_defaults")
                    .is_none()
            );
            assert_eq!(deserialize(&encoded).unwrap(), output);
        }
    }
}
