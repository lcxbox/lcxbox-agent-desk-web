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
fn tree_limit_counts_utf8_and_the_whole_last_row() {
    let mut value = json!({"ReadContext":{"DesktopUiInspect":{"nodes":[
        {"role":"button","name":"标题","object_ref":{"id":"e1"}},
        {"role":"button","name":"目标","object_ref":{"id":"e2"},"parent_index":0}
    ],"truncated":false}}});
    let remaining = MAX_TREE_BYTES - render(&value, None).unwrap().len();
    value["ReadContext"]["DesktopUiInspect"]["nodes"][1]["name"] =
        format!("目标{}", "x".repeat(remaining)).into();
    for extra in [0, 1] {
        let output = bounded(&mut value.clone(), None, MAX_TREE_BYTES + extra).unwrap();
        assert_eq!(output.len(), MAX_TREE_BYTES);
        assert!(!display_truncated(&output));
        assert!(output.contains("e2 button"));
    }
    let output = bounded(&mut value, None, MAX_TREE_BYTES - 1).unwrap();
    assert!(display_truncated(&output));
    assert!(output.contains("e1 button") && !output.contains("目标"));
    assert!(output.contains("n=1 cut=0"));
}

#[test]
fn hidden_alias_is_unusable_until_a_later_visible_inspection() {
    let mut req = ui_latest();
    let m = req.messages.last_mut().unwrap();
    let mut raw: Value = serde_json::from_str(&m.text).unwrap();
    let nodes = raw["ReadContext"]["DesktopUiInspect"]["nodes"]
        .as_array_mut()
        .unwrap();
    let mut hidden = nodes[0].clone();
    hidden["name"] = "假名 e3".repeat(5000).into();
    hidden["element_id"] = "third".into();
    hidden["object_ref"]["token"] = "third".into();
    hidden["is_protected"] = false.into();
    hidden["supported_actions"] = json!(["invoke"]);
    nodes[0]["name"] = "e3".into();
    nodes.push(hidden);
    m.replace_identifiers(raw.to_string());
    let sent = std::collections::HashSet::from([m.message_id.clone()]);
    let mut refs = UiReferenceState::default();
    refs.observe(&req.messages).unwrap();
    refs.register_message_ids(["receipt-prior", "receipt-current"])
        .unwrap();
    req.ui_references = Some(refs.clone());
    let (outputs, shown) =
        crate::ui_model_ids::extract_first_sent_tool_outputs(&req, &sent, &req.messages);
    let text = outputs[0].1.projected_text().unwrap();
    assert!(display_truncated(text) && text.len() <= MAX_TREE_BYTES);
    assert!(text.contains("e2 button") && !text.contains("假名"));
    refs.commit_visible_ui(&shown);
    let can_query = |refs: &UiReferenceState, id: &str| {
        refs.expand_arguments(
            crate::tool_names::DESKTOP_INSPECT_UI,
            &mut json!({"root_id":id}),
            &mut vec![],
        )
        .is_ok()
    };
    assert!(can_query(&refs, "e2"));
    assert!(!can_query(&refs, "e3"));
    let mut restored: UiReferenceState =
        serde_json::from_str(&serde_json::to_string(&refs).unwrap()).unwrap();
    assert!(!can_query(&restored, "e3"));
    restored.commit_visible_ui(&std::collections::BTreeMap::from([(
        "receipt-current".into(),
        std::collections::BTreeSet::from(["e2".into(), "e3".into()]),
    )]));
    assert!(can_query(&restored, "e3"));
}

#[test]
fn repeated_labels_preserve_every_id_value_and_real_parent() {
    let mut nodes = vec![
        json!({"object_ref":{"id":"e1"},"role":"AXGroup","name":"A"}),
        json!({"object_ref":{"id":"e2"},"role":"AXGroup","name":"B"}),
    ];
    for i in 0..6 {
        nodes.push(json!({"role":"AXStaticText","name":"星期日","parent_index":i/3,"object_ref":{"id":format!("e{}",i+3)},"value":(i%3).to_string(),"location":{"status":"unavailable"}}));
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
fn range_and_expansion_preserve_display_values_without_leaking_protected_states() {
    let mut node = json!({"object_ref":{"id":"e1"},"role":"slider","enabled":"enabled","is_protected":false,"value":"level 2","range":{"minimum":-10,"maximum":100,"value":37.5,"read_only":false,"small_change":0.5},"expansion":"partially_expanded","supported_actions":["set_expanded","set_range_value"]});
    let rendered = tree(json!([node]));
    assert!(rendered.contains("range=37.5[-10,100] small=0.5 expansion=partially_expanded"));
    assert!(rendered.contains("+nx"));
    assert!(rendered.contains("level 2"));
    node["is_protected"] = json!(true);
    let hidden = tree(json!([node]));
    for content in ["range=", "expansion=", "37.5", "level 2", "+nx"] {
        assert!(!hidden.contains(content));
    }
}

#[test]
fn controls_keep_actions_values_state_and_position_without_injected_lines() {
    let node = json!({"object_ref":{"id":"e1"},"role":"AXRadioButton/AXSegment","toggle_state":true,"value":"1","native_id":"target",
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
    b["object_ref"]["id"] = "e2".into();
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
                    let value: Value = serde_json::from_str(&projected.text).unwrap();
                    if usage == ModelUseCase::ContextCompression {
                        let compact = &value["ReadContext"]["DesktopUiInspect"]["nodes"][0];
                        assert_eq!(compact.get("supported_actions").is_some(), eligible);
                        if !eligible {
                            continue;
                        }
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
    let app = json!({"ReadContext":{"DesktopUiInspect":{"nodes":[{"object_ref":{"id":"a3","kind":"application"},"role":"AXApplication","application_state":"background","collapsed_children":8,"location":{"status":"outside_visible_area"}}],"truncated":false}}});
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
fn ui_source_and_display_have_independent_limits() {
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
                    n["object_ref"]["token"] = format!("token{i}").into();
                    n
                })
                .collect(),
        );
        let wrap = |ui: &Value| {
            serde_json::from_value::<desk_agent_protocol::OperationOutput>(
                json!({"ReadContext":{"DesktopUiInspect":ui}}),
            )
            .unwrap()
        };
        let output = wrap(ui);
        assert!(serde_json::to_vec(&output).unwrap().len() > MAX_TREE_BYTES);
        crate::conversation_attachment::source::validate_output(&output).unwrap();
        let mut projected = json!({"ReadContext":{"DesktopUiInspect":ui}});
        assert!(bounded(&mut projected, None, MAX_TREE_BYTES).unwrap().len() < MAX_TREE_BYTES);
        ui["nodes"][0]["name"] = "x".repeat(256 * 1024).into();
        let output = wrap(ui);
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
    let mut ui = json!({"nodes":[{"object_ref":{"id":"e1","kind":"ui_element"},"value":"from-another-observation"},{"element_id":"e2","location":{"window":{"id":"raw-window","kind":"window"}}}],"owner_selectable_windows":[{"object_ref":{"id":"raw-window"}}]});
    sanitize(&mut ui, refs, &m.message_id, View::Exact).unwrap();
    assert_eq!(ui["nodes"][1]["element_id"], "e2");
    for omitted in ["raw-window", "from-another-observation", "e1"] {
        assert!(!ui.to_string().contains(omitted));
    }
}

#[test]
fn precise_history_retains_explicit_window_and_node_fields() {
    let mut req = ui_latest();
    let m = req.messages.last_mut().unwrap();
    let mut raw: Value = serde_json::from_str(&m.text).unwrap();
    let window = json!({"token":"private-window","object_kind":"window","snapshot_id":"current"});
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

#[test]
fn focus_and_scope_round_trip_and_project_without_promoting_an_extra_match() {
    for count in [0, 1] {
        let mut req = ui_latest();
        let current = req.messages.last_mut().unwrap();
        let mut raw: Value = serde_json::from_str(&current.text).unwrap();
        let ui = &mut raw["ReadContext"]["DesktopUiInspect"];
        let mut focus = ui["nodes"][0].clone();
        focus["role"] = "AXTextField".into();
        focus["element_id"] = "field-token".into();
        focus["object_ref"]["token"] = "field-token".into();
        focus["name"] = "Title".into();
        focus["value"] = "Event".into();
        focus["is_protected"] = false.into();
        focus["focused"] = true.into();
        focus["text_selection"] = "range".into();
        focus["supported_actions"] = json!(["set_value"]);
        let window = json!({"token":"window-token","object_kind":"window","snapshot_id":"current"});
        focus["location"]["window"] = window.clone();
        ui["application_state"] = "background".into();
        ui["focus_node"] = focus;
        ui["context_ancestors"] = json!([{"object_ref":{"token":"scope-test","object_kind":"ui_element","snapshot_id":"current"},"role":"AXPopover"}]);
        ui["context_edges"] = json!([{"child":"focus","parent":{"ancestor":0}}]);
        if count == 0 {
            ui["nodes"] = json!([]);
        } else {
            ui["nodes"][0]["location"]["window"] = window;
            ui["context_edges"]
                .as_array_mut()
                .unwrap()
                .push(json!({"child":{"node":0},"parent":{"ancestor":0}}));
        }
        let typed =
            serde_json::from_str::<desk_agent_protocol::OperationOutput>(&raw.to_string()).unwrap();
        let serialized = serde_json::to_string(&typed).unwrap();
        assert_eq!(
            serde_json::from_str::<desk_agent_protocol::OperationOutput>(&serialized).unwrap(),
            typed
        );
        current.replace_identifiers(serialized);
        let mut refs = UiReferenceState::default();
        refs.observe(&req.messages).unwrap();
        let root = refs.unique_alias(&["e"], "scope-test").unwrap().to_string();
        let field = refs
            .unique_alias(&["e"], "field-token")
            .unwrap()
            .to_string();
        assert!(refs.observed_actions(&root).is_empty());
        let mut args = json!({"root_id":root,"query":"done"});
        refs.expand_arguments("desktop_inspect_ui", &mut args, &mut vec![])
            .unwrap();
        assert_eq!(args["root_id"], "scope-test");
        for (tool, mut input) in [
            ("desktop_inspect_ui", json!({"element_id":root})),
            (
                "desktop_inspect_ui",
                json!({"root_id":root,"element_only":true}),
            ),
            (
                "desktop_run_ui_actions",
                json!({"steps":[{"element_id":root}]}),
            ),
            (
                "desktop_send_background_input",
                json!({"action":{"element_id":root}}),
            ),
            ("desktop_preview_action", json!({"target_id":root})),
        ] {
            assert!(
                refs.expand_arguments(tool, &mut input, &mut vec![])
                    .is_err(),
                "{tool}"
            );
        }
        req.ui_references = Some(refs);
        let projected = project_request(&req);
        let text = &projected.messages.last().unwrap().text;
        assert!(text.contains(&format!("n={count} cut=0")), "{text}");
        assert!(
            text.contains(&format!("app=background focus={field}")),
            "{text}"
        );
        assert_eq!(text.matches("scope ").count(), 1, "{text}");
        assert!(
            text.contains(&format!(
                "scope {root} AXPopover\n    focus: {field} TextField"
            )),
            "{text}"
        );
        assert!(
            text.contains("focused text-range value=\"Event\""),
            "{text}"
        );
        assert!(text.contains("+v"), "{text}");
        assert_eq!(text.contains("No matching nodes"), count == 0);
        for token in [
            "field-token",
            "window-token",
            "scope-test",
            "native-opaque",
            "protected-field",
        ] {
            assert!(!text.contains(token), "{text}");
        }
        for usage in [ModelUseCase::Agent, ModelUseCase::ContextCompression] {
            let mut message = req.messages.last().unwrap().clone();
            crate::ui_model_ids::project_model_message(
                &mut message,
                req.ui_references.as_ref(),
                &req.result_locators,
                usage,
            );
            if usage == ModelUseCase::Agent {
                exact_nodes(&mut message, req.ui_references.as_ref());
            }
            let body: Value = serde_json::from_str(&message.text).unwrap();
            let ui = &body["ReadContext"]["DesktopUiInspect"];
            assert_eq!(ui["nodes"].as_array().unwrap().len(), count);
            assert_eq!(ui["focus_node"]["object_ref"]["id"], field);
            assert_eq!(ui["context_ancestors"][0]["object_ref"]["id"], root);
            assert!(!message.text.contains("scope-test"));
        }
    }
}

#[test]
fn display_edges_preserve_match_order_and_only_group_within_the_same_branch() {
    let mut ui = json!({
        "nodes":[
            {"object_ref":{"id":"e1"},"role":"AXButton","name":"Open"},
            {"object_ref":{"id":"e2"},"role":"AXButton","name":"Open"},
            {"object_ref":{"id":"e3"},"role":"AXButton","name":"Close"}],
        "focus_node":{"object_ref":{"id":"e4"},"role":"AXTextField","focused":true},
        "context_ancestors":[
            {"object_ref":{"id":"e10"},"role":"AXPopover"},
            {"object_ref":{"id":"e11"},"role":"AXList","name":"A"},
            {"object_ref":{"id":"e12"},"role":"AXList","name":"B"}],
        "context_edges":[
            {"child":{"ancestor":1},"parent":{"ancestor":0}},
            {"child":{"ancestor":2},"parent":{"ancestor":0}},
            {"child":{"node":0},"parent":{"ancestor":1}},
            {"child":{"node":1},"parent":{"ancestor":2}},
            {"child":{"node":2},"parent":{"ancestor":1}},
            {"child":"focus","parent":{"ancestor":1}}],
        "truncated":false
    });
    let output = render(&json!({"ReadContext":{"DesktopUiInspect":ui}}), None).unwrap();
    assert!(
        output.contains("scope e10 AXPopover\n    scope e11 AXList \"A\"\n      focus: e4"),
        "{output}"
    );
    assert!(output.contains("parent e11\n    e3"), "{output}");
    assert_eq!(output.matches("scope e11").count(), 1);
    assert!(output.find("e1 Button").unwrap() < output.find("e2 Button").unwrap());
    ui["context_edges"] = json!([{"child":"focus","parent":{"node":1}}]);
    ui["context_ancestors"] = json!([]);
    let output = render(&json!({"ReadContext":{"DesktopUiInspect":ui}}), None).unwrap();
    assert!(
        output.contains("e2 Button \"Open\" loc=unavailable\n    focus: e4"),
        "{output}"
    );
}

#[test]
fn separate_windows_do_not_share_a_window_default_or_a_focus_parent() {
    let observation = json!({"ReadContext":{"DesktopUiInspect":{
        "truncated":false,"application_state":"foreground","nodes":[
        {"object_ref":{"id":"e1"},"role":"AXButton","location":{"window":{"id":"w1"}}},
        {"object_ref":{"id":"e2"},"role":"AXButton","location":{"window":{"id":"w1"}}}],
        "focus_node":{"object_ref":{"id":"e3"},"role":"AXTextField","focused":true,"location":{"window":{"id":"w2"}}},
        "context_ancestors":[{"object_ref":{"id":"e4"},"role":"AXPopover"}],
        "context_edges":[{"child":"focus","parent":{"ancestor":0}}]}}});
    let text = render(&observation, None).unwrap();
    assert_eq!(
        text.lines().next(),
        Some("UI n=2 cut=0 app=foreground focus=e3")
    );
    assert!(text.contains("scope e4 AXPopover\n    focus: e3 TextField focused win=w2 loc=unavailable\n  e1 Button win=w1"),"{text}");
}

#[test]
fn an_exact_read_reports_its_scope_without_inventing_a_second_target() {
    let mut ui = json!({"truncated":false,"nodes":[{"object_ref":{"id":"e1"},"role":"AXTextField","focused":false}],
        "context_ancestors":[{"object_ref":{"id":"e2"},"role":"AXPopover"}],
        "context_edges":[{"child":{"node":0},"parent":{"ancestor":0}}]});
    for focused in [false, true] {
        ui["nodes"][0]["focused"] = focused.into();
        let text = render(&json!({"ReadContext":{"DesktopUiInspect":ui}}), None).unwrap();
        assert_eq!(text.contains("focus=e1"), focused);
        assert!(text.starts_with("UI n=1 cut=0"));
        assert!(
            text.contains("scope e2 AXPopover\n    e1 TextField focused"),
            "{text}"
        );
        assert!(!text.contains("focus: "));
    }
}
