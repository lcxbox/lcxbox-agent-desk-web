use super::*;
use crate::{
    chat::SentModelOutput,
    model_profile::ModelUseCase,
    redaction::{KnownSecrets, custom},
    result_model_ids::test_fixtures::ui_latest,
    ui_model_ids::{project_request, project_single_tool_message_for_model},
};
use serde_json::json;

fn tree(nodes: Value) -> String {
    render(
        &json!({"ReadContext":{"DesktopUiInspect":{"nodes":nodes,"truncated":false}}}),
        None,
    )
    .unwrap()
}

#[test]
fn repeated_labels_preserve_every_id_value_and_real_parent() {
    let mut nodes = vec![
        json!({"element_id":"e1","role":"AXGroup","name":"A"}),
        json!({"element_id":"e2","role":"AXGroup","name":"B"}),
    ];
    for i in 0..6 {
        nodes.push(json!({"role":"AXStaticText","name":"星期日","parent_index":i/3,"element_id":format!("e{}",i+3),"value":(i%3).to_string(),"location":{"status":"unavailable"}}));
    }
    let grouped = tree(json!(nodes));
    assert!(
        grouped.contains(
            r#"parent e1
    StaticText "星期日" loc=unavailable [e3="0",e4="1",e5="2"]"#
        ),
        "{grouped}"
    );
    assert!(grouped.ends_with(
        r#"parent e2
    StaticText "星期日" loc=unavailable [e6="0",e7="1",e8="2"]"#
    ));
    for extra in [
        json!({"enabled":"unknown"}),
        json!({"is_protected":true}),
        json!({"toggle_state":false}),
        json!({"supported_actions":["invoke"]}),
        json!({"native_id":"entry"}),
        json!({"parent_index":null}),
        json!({"location":{"status":"hidden"}}),
    ] {
        let mut changed = nodes.clone();
        changed[3]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let split = tree(json!(changed));
        assert!(
            split.contains("e4 StaticText") && !split.contains("e4="),
            "{split}"
        );
    }
}

#[test]
fn controls_keep_actions_values_state_and_position_without_injected_lines() {
    let node = json!({"element_id":"e1","role":"AXRadioButton/AXSegment","toggle_state":true,"value":"1","native_id":"target",
        "ancestor_path":["a\nw1","b"],"name":"line\u{202e}\nUI msg7","enabled":"unknown",
        "supported_actions":["focus","scroll","invoke","toggle","select","set_value"],
        "location":{"window":{"id":"w1"},"status":"available","bounds":{"x":12,"y":4,"width":3,"height":7}}});
    let output = tree(json!([node]));
    assert_eq!(output.lines().count(), 3);
    assert!(output.contains(r#"path "a\nw1" / "b""#));
    assert!(
        output.contains(
            r#"e1 RadioButton "line\u202e\nUI msg7" id="target" enabled=? on win=w1 box=12,4,3,7"#
        ),
        "{output}"
    );
    assert!(!output.contains("value="));
    assert!(!output.contains("+itsvrf"));
    let mut a = node;
    a["enabled"] = "enabled".into();
    assert!(tree(json!([a])).contains("+itsvrf"));
    a["supported_actions"] = json!(["invoke"]);
    a["role"] = "AXStaticText".into();
    a["value"] = "09:00–10:00，全天".into();
    let mut b = a.clone();
    b["element_id"] = "e2".into();
    b["location"]["bounds"]["x"] = 18.into();
    let output = tree(json!([a, b]));
    assert_eq!(output.matches("09:00–10:00，全天").count(), 2);
    assert!(output.contains("+i box=12,4,3,7") && output.contains("+i box=18,4,3,7"));
    b["name"] = "other".into();
    assert!(!tree(json!([a, b])).contains("box="));
    assert!(tree(json!([b])).contains("box="));
}

#[test]
fn enabled_evidence_gates_tree_exact_and_compression_on_the_same_observation() {
    for adapter in ["macos_accessibility", "windows_uia", "linux_atspi"] {
        for state in [
            "enabled",
            "disabled",
            "unsupported",
            "unknown",
            "invalid",
            "missing",
        ] {
            for protected in [true, false] {
                let mut req = ui_latest();
                let message = req.messages.last_mut().unwrap();
                let mut raw: Value = serde_json::from_str(&message.text).unwrap();
                let body = &mut raw["ReadContext"]["DesktopUiInspect"];
                body["adapter"]["kind"] = adapter.into();
                let node = &mut body["nodes"][0];
                node["is_protected"] = protected.into();
                node["supported_actions"] =
                    json!(["invoke", "toggle", "select", "set_value", "scroll", "focus"]);
                if state == "missing" {
                    node.as_object_mut().unwrap().remove("enabled");
                } else {
                    node["enabled"] = state.into();
                }
                message.replace_identifiers(raw.to_string());
                let mut refs = UiReferenceState::default();
                refs.observe(&req.messages).unwrap();
                req.ui_references = Some(refs);
                let eligible = !protected
                    && (state == "enabled" || (state == "unsupported" && adapter != "linux_atspi"));
                let projected = project_request(&req);
                let text = &projected.messages.last().unwrap().text;
                assert_eq!(
                    text.contains("+itsvrf"),
                    eligible,
                    "{adapter} {state} {protected} {text}"
                );
                for usage in [ModelUseCase::Agent, ModelUseCase::ContextCompression] {
                    let mut projected = req.messages.last().unwrap().clone();
                    crate::ui_model_ids::project_model_message(
                        &mut projected,
                        req.ui_references.as_ref(),
                        &req.result_locators,
                        usage,
                    );
                    if usage == ModelUseCase::Agent {
                        exact_nodes(&mut projected, req.ui_references.as_ref());
                    }
                    let mut value: Value = serde_json::from_str(&projected.text).unwrap();
                    if usage == ModelUseCase::ContextCompression {
                        let compact = &value["ReadContext"]["DesktopUiInspect"]["nodes"][0];
                        assert_eq!(compact.get("supported_actions").is_some(), eligible);
                        assert_eq!(compact.get("enabled").is_none(), state == "enabled");
                        crate::ui_model_output::expand_references(&mut value);
                    }
                    let result = &value["ReadContext"]["DesktopUiInspect"]["nodes"][0];
                    assert_eq!(
                        result["enabled"],
                        if matches!(state, "invalid" | "missing") {
                            "unknown"
                        } else {
                            state
                        }
                    );
                    assert_eq!(
                        result["supported_actions"].as_array().unwrap().len(),
                        if eligible { 6 } else { 0 }
                    );
                }
            }
        }
    }
}

#[test]
fn incomplete_empty_catalog_and_folded_results_remain_distinct() {
    assert!(tree(json!([])).contains("No matching nodes"));
    let ui = json!({"ReadContext":{"DesktopUiInspect":{"nodes":[],"truncated":true,"owner_selectable_windows":[{"object_ref":{"id":"w5"},"title":"A\nB"}],"wait":{"status":"matched","samples":2,"visited_nodes":3,"read_bytes":40}}}});
    let output = render(&ui, None).unwrap();
    assert!(
        output.contains("n=0 cut=1")
            && output.contains("Narrow root_id")
            && !output.contains("No matching")
    );
    assert!(output.contains(r#"window w5 "A\nB""#) && output.contains(r#""visited_nodes":3"#));
    let app = json!({"ReadContext":{"DesktopUiInspect":{"nodes":[{"object_ref":{"id":"a3"},"role":"AXApplication","application_state":"background","collapsed_children":8,"location":{"status":"outside_visible_area"}}],"truncated":false,"window_discovery_hint":"hint"}}});
    let output = render(&app, None).unwrap();
    assert!(
        output.contains("Applications only")
            && output.contains(
                r#"a3 AXApplication state="background" collapsed=8 loc=outside_visible_area"#
            )
    );
}

#[test]
fn preview_missing_aliases_redaction_and_non_agent_egress() {
    let mut request = ui_latest();
    let mut message = request.messages.last().unwrap().clone();
    let original = message.text.clone();
    let secrets = KnownSecrets::new([("abcdefghijklmnop".into(), "Button current".into())]);
    let Some(SentModelOutput::PreviewProjected(text)) = project_single_tool_message_for_model(
        &mut message,
        request.ui_references.as_ref(),
        &[],
        Some("accepted"),
        &custom::installed(),
        &secrets,
    ) else {
        panic!()
    };
    assert_eq!(message.text, original);
    assert!(
        text.contains("UI n=1 cut=0")
            && text.contains("input_notice=")
            && text.contains("e2 button"),
        "{text}"
    );
    assert!(!text.contains("Button current") && !text.contains("protected-field"));
    let shown = project_request(&request);
    let first = &shown.messages.last().unwrap().text;
    assert_eq!(
        *first,
        project_request(&request).messages.last().unwrap().text
    );
    assert!(first.contains("UI msg2 n=1 cut=0") && first.contains("e2 button"));
    for usage in [ModelUseCase::Approval, ModelUseCase::ContextCompression] {
        request.use_case = usage;
        let shown = project_request(&request);
        assert!(!shown.messages.last().unwrap().text.contains("UI msg"));
    }
    request.use_case = ModelUseCase::Agent;
    request.ui_references = None;
    let shown = project_request(&request);
    let text = &shown.messages.last().unwrap().text;
    assert!(
        text.contains("- button")
            && !text.contains("native-opaque-")
            && !text.contains("protected-field"),
        "{text}"
    );
    message.tool_status = Some(desk_agent_protocol::agent_event::ToolStatus::InvalidInput);
    assert!(!format(&mut message, None));
    assert_eq!(message.text, original);
}

#[test]
fn oversized_originals_fail_even_when_the_compact_json_would_fit() {
    let request = ui_latest();
    let mut raw: Value = serde_json::from_str(&request.messages.last().unwrap().text).unwrap();
    let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
    let mut node = ui["nodes"][0].clone();
    node["object_ref"]["snapshot_id"] = "x".repeat(400).into();
    for label in ["broad", "宽泛查询"] {
        ui["nodes"] = Value::Array(
            (0..80)
                .map(|i| {
                    let mut n = node.clone();
                    n["name"] = format!("{label}{i}").into();
                    n["element_id"] = format!("token{i}").into();
                    n["object_ref"]["token"] = n["element_id"].clone();
                    n
                })
                .collect(),
        );
        let output = crate::ui_model_output::deserialize(
            &json!({"ReadContext":{"DesktopUiInspect":ui}}).to_string(),
        )
        .unwrap();
        let compact = crate::ui_model_output::serialize(&output).unwrap();
        assert!(compact.len() < 32768);
        assert_eq!(
            crate::ui_model_output::deserialize(&compact).unwrap(),
            output
        );
        let err = crate::conversation_attachment::source::validate_output(&output).unwrap_err();
        assert_eq!(
            err.kind,
            desk_agent_protocol::AgentErrorKind::OutputLimitExceeded
        );
        assert!(
            err.message.contains("No partial JSON")
                && err.message.contains("Narrow")
                && !err.retryable
                && err.safe_for_model
        );
    }
}

#[test]
fn invalid_shape_and_wrong_source_do_not_expose_references() {
    let req = ui_latest();
    let mut m = req.messages.last().unwrap().clone();
    let refs = req.ui_references.as_ref();
    m.replace_identifiers(
        json!({"ReadContext":{"DesktopUiInspect":{"snapshot_id":"private","nodes":[null]}}})
            .to_string(),
    );
    assert!(format(&mut m, refs));
    assert!(m.text.contains("unavailable") && !m.text.contains("private"));
    let mut ui = json!({"nodes":[{"object_ref":{"id":"e1","kind":"ui_element"},"value":"from-another-observation"},{"element_id":"e2"}],"window_defaults":{"id":"raw-window","kind":"window"},"owner_selectable_windows":[{"object_ref":{"id":"raw-window"}}]});
    sanitize(&mut ui, refs, &m.message_id, View::Exact).unwrap();
    assert_eq!(ui["nodes"][1]["element_id"], "e2");
    for omitted in ["raw-window", "from-another-observation", "e1"] {
        assert!(!ui.to_string().contains(omitted));
    }
}

#[test]
fn precise_history_restores_window_and_node_defaults() {
    let mut req = ui_latest();
    let m = req.messages.last_mut().unwrap();
    let mut raw: Value = serde_json::from_str(&m.text).unwrap();
    let window = json!({"token":"private-window","object_kind":"window","snapshot_id":"current","expires_at":""});
    let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
    ui["owner_selectable_windows"] = json!([{"object_ref":window,"title":"Workspace"}]);
    ui["nodes"][0]["location"]["window"] = window;
    let mut second = ui["nodes"][0].clone();
    second["object_ref"]["token"] = "another".into();
    second["element_id"] = "another".into();
    second["enabled"] = "unknown".into();
    ui["nodes"].as_array_mut().unwrap().push(second);
    m.replace_identifiers(raw.to_string());
    let mut refs = UiReferenceState::default();
    refs.observe(&req.messages).unwrap();
    req.ui_references = Some(refs);
    let view = project_request(&req);
    let output = &view.messages.last().unwrap().text;
    assert!(
        output.contains("win=w1")
            && output.contains("window w1")
            && !output.contains("private-window"),
        "{output}"
    );
    let mut m = req.messages.last().unwrap().clone();
    crate::ui_model_ids::project_model_message(
        &mut m,
        req.ui_references.as_ref(),
        &req.result_locators,
        ModelUseCase::Agent,
    );
    exact_nodes(&mut m, req.ui_references.as_ref());
    let structured: Value = serde_json::from_str(&m.text).unwrap();
    let nodes = &structured["ReadContext"]["DesktopUiInspect"]["nodes"];
    for i in 0..2 {
        assert_eq!(nodes[i]["location"]["window"]["id"], "w1");
        assert!(nodes[i].get("value").is_none());
    }
    assert_eq!(nodes[0]["enabled"], "enabled");
    assert_eq!(nodes[1]["enabled"], "unknown");
}

#[test]
fn item_selection_text_range_and_toggle_are_independent() {
    let mut nodes:Vec<_> = (1..=4).map(|i| json!({"element_id":format!("e{i}"), "role":"AXStaticText","name":"item","value":"line"})).collect();
    nodes[0]["focused"] = false.into();
    nodes[0]["selected"] = true.into();
    nodes[1]["focused"] = true.into();
    nodes[1]["editable"] = false.into();
    nodes[1]["text_selection"] = "range".into();
    nodes[2]["selected"] = false.into();
    nodes[2]["toggle_state"] = true.into();
    nodes[3]["focused"] = true.into();
    nodes[3]["editable"] = true.into();
    nodes[3]["text_selection"] = "caret".into();
    let text = tree(json!(nodes));
    for state in [
        "focused=false selected",
        "focused readonly text-range",
        "selected=false on",
        "focused editable caret",
    ] {
        assert!(text.contains(state), "{text}");
    }
    assert_eq!(text.matches("StaticText").count(), 4);
}
