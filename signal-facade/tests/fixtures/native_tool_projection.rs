// Each host invokes its production Messages renderer on the same mixed batch.
use desk_diagnose_core::{
    chat::{ChatMessage, ChatRole, ToolCallRef, ToolChoice, ToolSpec},
    native_tools::{LoadedTools, NativeTools},
    prompt::ResponseFormatSpec,
    seam::ModelRequest,
};
use serde_json::{Value, json};

pub fn verify(render: impl Fn(&ModelRequest) -> Value) {
    let load = "describe_tools";
    let capture = "screenshot";
    let extra = "added";
    let assistant = ChatMessage::agent_tool_calls(
        "a",
        "",
        vec![
            ToolCallRef {
                id: "pic".into(),
                name: capture.into(),
                arguments_json: "{}".into(),
            },
            ToolCallRef {
                id: "load".into(),
                name: load.into(),
                arguments_json: r#"{"tool_names":["added"]}"#.into(),
            },
        ],
    );
    let mut picture = ChatMessage::tool_result("t1", "pic", "picture");
    picture.image_data_urls = vec!["data:image/jpeg;base64,AQID".into()];
    let mut request = ModelRequest::text_only(
        vec![
            assistant,
            picture,
            ChatMessage::text("u", ChatRole::User, "interruption"),
            ChatMessage::tool_result("t2", "load", "loaded"),
        ],
        ResponseFormatSpec::None,
    );
    request.use_case = desk_diagnose_core::model_profile::ModelUseCase::Agent;
    request.tools = [extra, load, capture]
        .map(|name| ToolSpec {
            name: name.into(),
            description: "description".into(),
            parameters_schema: json!({"type":"object"}),
        })
        .into();
    request.tool_choice = ToolChoice::Auto;
    let ordinary = render(&request);
    assert_eq!(ordinary["messages"][1]["content"][1]["type"], "image");
    assert_eq!(ordinary["messages"][3]["content"][0]["content"], "loaded");
    request.native_tools = Some(Box::new(NativeTools {
        initial: vec![load.into(), capture.into()],
        results: vec![LoadedTools {
            batch_id: "a".into(),
            message_id: "t2".into(),
            call_id: "load".into(),
            names: vec![extra.into()],
            guidance: "specialized rule".into(),
        }],
        ..NativeTools::default()
    }));
    let native = render(&request);
    use desk_diagnose_core::prompt_cache::wire_context_bytes;
    let mut delta = request.clone();
    delta.native_tools.as_mut().unwrap().initial.clear();
    let added = desk_diagnose_core::native_tools::appended_context_bytes(render(&delta));
    let mut before = native.clone();
    before["tools"].as_array_mut().unwrap().truncate(2);
    before["messages"] = json!([{"role":"user","content":"prior"}]);
    let mut after = native.clone();
    after["messages"]
        .as_array_mut()
        .unwrap()
        .insert(0, before["messages"][0].clone());
    assert_eq!(
        added,
        wire_context_bytes(&after) - wire_context_bytes(&before)
    );
    let tools = native["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [load, capture, extra]
    );
    assert!(tools[..2].iter().all(|t| t.get("defer_loading").is_none()));
    assert_eq!(tools[2]["defer_loading"], true);
    assert!(tools[2].get("cache_control").is_none());
    let messages = native["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], ordinary["messages"][0]);
    assert_eq!(messages[2], ordinary["messages"][2]);
    let batch = messages[1]["content"].as_array().unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["tool_use_id"], "pic");
    assert_eq!(batch[0]["content"][0]["text"], "picture");
    assert_eq!(
        batch[0]["content"][1],
        ordinary["messages"][1]["content"][1]
    );
    assert_eq!(batch[1]["tool_use_id"], "load");
    assert_eq!(
        batch[1]["content"],
        json!([
            {"type":"text","text":"loaded"},
            {"type":"tool_reference","tool_name":"added"},
            {"type":"text","text":"specialized rule"}
        ])
    );
    assert_eq!(native, render(&request));
    assert_eq!(request.messages[3].text, "loaded");
}

pub fn bound_profile(
    mut profile: desk_diagnose_core::model_profile::ModelRequestProfile,
) -> desk_diagnose_core::model_profile::ModelRequestProfile {
    profile.anthropic_prefix_binding = true;
    profile.reasoning_contract =
        desk_diagnose_core::model_profile::ReasoningContract::AnthropicMessages;
    profile.request_options =
        json!({"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}});
    profile
}

pub fn verify_observation(
    source: &desk_diagnose_core::replay::SourceContextKey,
    render: impl Fn(&ModelRequest) -> desk_diagnose_core::prompt_cache::ProjectedBody,
) {
    use desk_diagnose_core::replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition};
    let mut agent = ChatMessage::text("answer", ChatRole::Assistant, "done");
    agent.replay_disposition = Some(ReplayDisposition::Present {
        envelope: ProviderReplayEnvelope::new(
            ReplayCodec::AnthropicContentBlocks,
            source.clone(),
            json!([
                {"type":"thinking","thinking":"private","signature":"signed"},
                {"type":"text","text":"done"}
            ]),
        ),
    });
    let mut request = ModelRequest::text_only(
        vec![
            ChatMessage::text("system", ChatRole::System, "stable"),
            ChatMessage::text("question", ChatRole::User, "hello"),
            agent,
            ChatMessage::system_event(desk_diagnose_core::runtime_context::MESSAGE_ID, "state"),
        ],
        ResponseFormatSpec::None,
    );
    request.use_case = desk_diagnose_core::model_profile::ModelUseCase::Agent;
    for pinned in [None, Some(source.clone())] {
        request.pinned_source_context_key = pinned;
        let projection = render(&request);
        let mut final_body = projection.body.clone();
        assert!(
            projection
                .thinking_prefix
                .unwrap()
                .invalidated
                .contains("answer")
        );
        assert_eq!(
            final_body["messages"][1]["content"],
            json!([{"type":"text","text":"done","cache_control":{"type":"ephemeral"}}])
        );
        assert_eq!(
            desk_diagnose_core::prompt_cache::observe(&mut final_body, None, b"test-key", source),
            projection.cache_projection
        );
        assert_eq!(final_body, projection.body);
        request.preparation = Some(Box::new(
            desk_diagnose_core::model_preparation::ModelRequestPreparation::measure(
                &final_body,
                &request,
                131_072,
            )
            .unwrap(),
        ));
        let sent = render(&request);
        desk_diagnose_core::model_preparation::ModelRequestPreparation::verify_send(
            &sent.body, &request, 131_072,
        )
        .unwrap();
        assert_eq!(sent.cache_projection, projection.cache_projection);
        assert_eq!(sent.body, final_body);
        // Evaluate two independent suffixes against exactly the same committed projection.
        let previous = sent.cache_projection.unwrap();
        let mut trial = request.clone();
        trial.preparation = None;
        trial.previous_cache_projection = Some(previous.clone());
        trial
            .messages
            .push(ChatMessage::text("extra", ChatRole::User, "x".repeat(8192)));
        let full = render(&trial);
        trial.messages.pop();
        trial.messages.push(ChatMessage::text(
            "extra",
            ChatRole::User,
            "bounded evidence",
        ));
        let short = render(&trial);
        let a = full.cache_projection.unwrap();
        let b = short.cache_projection.unwrap();
        assert_eq!(a.binding, previous.binding);
        assert_eq!(b.binding, previous.binding);
        assert_eq!(a.common_prefix_blocks, b.common_prefix_blocks);
        assert!(a.common_prefix_blocks > 0);
        assert_eq!(a.anchor, b.anchor);
        assert!(
            desk_diagnose_core::prompt_cache::wire_context_bytes(&short.body)
                < desk_diagnose_core::prompt_cache::wire_context_bytes(&full.body)
        );
        assert_eq!(render(&request).body, final_body);
    }
}

/// Compare model-facing pairs without changing the host tool registry.
pub fn programmatic_file_selection(render: impl Fn(&ModelRequest) -> Value) {
    use desk_diagnose_core::prompt_cache::wire_context_bytes;
    const SEARCH: &str = "search_text_files";
    const READ: &str = "read_text_file";
    const COMBINED: &str = "test_select_file_evidence";
    let args = json!({"directory":"d1","relative_path":"src/one.rs","query":"^fn target"});
    let ranges = json!({"directory":"d1","relative_path":"src/one.rs","ranges":[
        {"start_line":10,"end_line":40},{"start_line":100,"end_line":130}
    ]});
    let segments = [10, 100].map(|start| {
        let text = (start..=start + 30)
            .map(|line| match line - start {
                0 => format!("caller {line}"),
                20 => "fn target() {}".into(),
                _ => format!("line {line}"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        json!({"lines":[start,start+30],"text":text})
    });
    let evidence = json!({"file":"f1","segments":segments});
    let located = json!({"files":[{"file":"f1","lines":[30,120]}],"truncated":false});
    let combined = json!({"search":located,"read":evidence,"version_comparison":"unconfirmed"});
    let trial = |calls: &[(&str, Value, Value)]| {
        let mut request = ModelRequest::text_only(
            vec![ChatMessage::text(
                "q",
                ChatRole::User,
                "Identify the callers.",
            )],
            ResponseFormatSpec::None,
        );
        request.use_case = desk_diagnose_core::model_profile::ModelUseCase::Agent;
        request.tool_choice = ToolChoice::Auto;
        for (i, (name, input, output)) in calls.iter().enumerate() {
            let id = format!("call{i}");
            request.tools.push(ToolSpec {
                name:(*name).into(),description:"Select evidence from the approved file.".into(),
                parameters_schema:json!({"type":"object","properties":input.as_object().unwrap().iter().map(|(k,v)|(k.clone(),json!({"type":if v.is_array() {"array"} else {"string"}}))).collect::<serde_json::Map<_,_>>()})
            });
            request.messages.push(ChatMessage::agent_tool_calls(
                format!("a{i}"),
                "",
                vec![ToolCallRef {
                    id: id.clone(),
                    name: (*name).into(),
                    arguments_json: input.to_string(),
                }],
            ));
            request.messages.push(ChatMessage::tool_result(
                format!("r{i}"),
                id,
                output.to_string(),
            ));
        }
        let body = render(&request);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1 + 2 * calls.len());
        for (i, (name, _, output)) in calls.iter().enumerate() {
            let call = &messages[1 + 2 * i]["content"][0];
            let result = &messages[2 + 2 * i]["content"][0];
            assert_eq!(call["name"], *name);
            assert_eq!(call["type"], "tool_use");
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], call["id"]);
            assert_eq!(result["content"], output.to_string());
        }
        wire_context_bytes(&body)
    };
    let ordinary = trial(&[(SEARCH, args.clone(), located), (READ, ranges, evidence)]);
    let grouped = trial(&[(COMBINED, args, combined)]);
    eprintln!(
        "programmatic_file_selection Messages ordinary_pairs=2 bytes={ordinary} grouped_pairs=1 bytes={grouped}"
    );
}

pub fn result_overlap(render: impl Fn(&ModelRequest) -> Value) {
    let request = desk_diagnose_core::result_model_ids::test_fixtures::overlapping_reads();
    let body = render(&request);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    assert!(!body.to_string().contains("load_conversation_history"));
    let reads = [1, 3].map(|i| {
        let call = &messages[i]["content"][0];
        let result = &messages[i + 1]["content"][0];
        assert_eq!(call["name"], "read_text_file");
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], call["id"]);
        serde_json::from_str::<Value>(result["content"].as_str().unwrap()).unwrap()
    });
    let [base, delta] = reads;
    assert_eq!(delta["file"], base["file"]);
    assert_eq!(
        delta["same_as_previous_content_utf8"]["lines"],
        json!([61, 120])
    );
    assert!(delta.get("content_utf8").is_none());
    assert_eq!(delta["segments"][0]["lines"], json!([121, 180]));
    let rebuilt = base["content_utf8"]
        .as_str()
        .unwrap()
        .split_inclusive('\n')
        .skip(60)
        .collect::<String>()
        + delta["segments"][0]["text"].as_str().unwrap();
    assert_eq!(
        rebuilt,
        (61..=180)
            .map(|n| format!("observed line {n}\n"))
            .collect::<String>()
    );
}

pub fn ui_latest(render: impl Fn(&ModelRequest) -> Value) {
    verify_desktop_definitions(&render);
    let request = desk_diagnose_core::result_model_ids::test_fixtures::ui_latest();
    let body = render(&request);
    let wire = body.to_string();
    for forbidden in [
        "Button prior",
        "native-opaque-",
        "native-owner",
        "protected-field",
        "retirements",
    ] {
        assert!(!wire.contains(forbidden), "leaked {forbidden}");
    }
    let [old, new] = if let Some(input) = body["input"].as_array() {
        let results = input
            .iter()
            .filter(|v| v["type"] == "function_call_output")
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        [0, 1].map(|i| {
            let result = results[i];
            assert!(input.iter().any(|v| v["type"] == "function_call"
                && v["name"] == "inspect_desktop_ui"
                && v["call_id"] == result["call_id"]));
            result["output"].as_str().unwrap()
        })
    } else {
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        [1, 3].map(|i| {
            if messages[i + 1]["role"] == "tool" {
                let call = &messages[i]["tool_calls"][0];
                assert_eq!(call["function"]["name"], "inspect_desktop_ui");
                assert_eq!(messages[i + 1]["tool_call_id"], call["id"]);
                return messages[i + 1]["content"].as_str().unwrap();
            }
            let call = &messages[i]["content"][0];
            let result = &messages[i + 1]["content"][0];
            assert_eq!(call["name"], "inspect_desktop_ui");
            assert_eq!(result["type"], "tool_result");
            assert_eq!(result["tool_use_id"], call["id"]);
            result["content"].as_str().unwrap()
        })
    };
    let old: Value = serde_json::from_str(old).unwrap();
    assert_eq!(old["reason"], "superseded");
    assert_eq!(old["nodes"], 1);
    assert_eq!(old["historical_only"], true);
    assert_eq!(old["result_message_id"], "msg1");
    assert!(new.contains("UI msg2 n=1 cut=0"), "{new}");
    assert!(new.lines().any(|l| l.trim_start().starts_with('e')
        && l.contains("Button current")
        && l.contains(" protected")));
    assert!(!new.contains("changes"));

    verify_mixed_overviews(request.clone(), &render);
    if body["messages"][2]["role"] == "tool" {
        verify_desktop_replay(request, render);
    }
}

fn verify_mixed_overviews(mut request: ModelRequest, render: impl Fn(&ModelRequest) -> Value) {
    for (i, depth, limit) in [(1, 14, 400), (3, 6, 120)] {
        request.messages[i].tool_calls[0].arguments_json =
            json!({"max_depth":depth,"max_nodes":limit}).to_string();
        let result = &mut request.messages[i + 1];
        let mut tree: Value = serde_json::from_str(&result.text).unwrap();
        let nodes = tree["ReadContext"]["DesktopUiInspect"]["nodes"]
            .as_array_mut()
            .unwrap();
        let mut grid = nodes[0].clone();
        grid["object_ref"]["token"] = json!(format!("native-opaque-grid-{i}"));
        grid["element_id"] = grid["object_ref"]["token"].clone();
        grid["role"] = json!("AXGrid");
        grid["name"] = json!(format!("Grid {i}"));
        grid["parent_index"] = json!(0);
        grid["collapsed_children"] = json!(i * 10);
        nodes.push(grid);
        result.text = tree.to_string();
    }
    request.messages[1].tool_calls.push(ToolCallRef {
        id: "desktop".into(),
        name: "inspect_desktop_session".into(),
        arguments_json: "{}".into(),
    });
    request.messages.insert(3, ChatMessage::tool_result("receipt-desktop", "desktop",
        json!({"ReadContext":{"DesktopSessionInspect":{
            "session":{"object_kind":"desktop_session","token":"native-opaque-session","snapshot_id":"desktop","expires_at":""},
            "os":"macos","interactive_session_incarnation":"desktop",
            "active_application_name":"SessionHost","displays":[]
        }}}).to_string()));
    request
        .ui_references
        .as_mut()
        .unwrap()
        .observe(&request.messages)
        .unwrap();
    let wire = render(&request).to_string();
    for retained in [
        "superseded",
        "inspect_desktop_session",
        "SessionHost",
        "UI msg2 n=2 cut=0",
        "collapsed=30",
    ] {
        assert!(wire.contains(retained), "missing {retained}");
    }
    for omitted in [
        "collapsed=10",
        "Button prior",
        "native-opaque-",
        "protected-field",
    ] {
        assert!(!wire.contains(omitted), "leaked {omitted}");
    }
}

// Run with each host's Chat Completions adapter. Exercise the same replay
// after reopening messages, with an earlier tool chain and an owner follow-up.
fn verify_desktop_replay(mut request: ModelRequest, render: impl Fn(&ModelRequest) -> Value) {
    use desk_diagnose_core::{
        model_profile::WireProtocol,
        replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition, SourceContextKey},
    };
    let source = SourceContextKey::derive(
        WireProtocol::OpenAiChatCompletions,
        "test",
        "model:1",
        "test",
    );
    request.messages.insert(
        3,
        ChatMessage::text("follow-up", ChatRole::User, "Check again"),
    );
    let frame = json!({"ReadContext":{"ScreenCaptureCurrent":{"window":{
        "object_kind":"window","snapshot_id":"desktop","token":"window-original-token","expires_at":"2030-01-01T00:00:00Z"
    },"width":20,"height":10}}});
    for (id, tool) in [
        ("capture", "read_current_screen"),
        ("recall", "read_conversation_attachment"),
    ] {
        request.messages.push(ChatMessage::agent_tool_calls(
            format!("action-{id}"),
            "",
            vec![ToolCallRef {
                id: id.into(),
                name: tool.into(),
                arguments_json: "{}".into(),
            }],
        ));
        request.messages.push(ChatMessage::tool_result(
            format!("result-{id}"),
            id,
            frame.to_string(),
        ));
    }
    request
        .ui_references
        .as_mut()
        .unwrap()
        .observe(&request.messages)
        .unwrap();
    for i in [1, 4, 6, 8] {
        request.messages[i].replay_disposition = Some(ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope::new(
                ReplayCodec::OpenAiReasoningContent,
                source.clone(),
                json!(format!("synthetic-{i}")),
            ),
        });
    }
    let wire = render(&request);
    for i in [1, 4, 6, 8] {
        assert_eq!(
            wire["messages"][i]["reasoning_content"],
            format!("synthetic-{i}")
        );
    }
    for i in [7, 9] {
        let frame: Value =
            serde_json::from_str(wire["messages"][i]["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            frame["ReadContext"]["ScreenCaptureCurrent"]["window"]["id"],
            "w1"
        );
    }
    assert!(!wire.to_string().contains("window-original-token"));
    request.messages =
        serde_json::from_slice(&serde_json::to_vec(&request.messages).unwrap()).unwrap();
    assert_eq!(wire, render(&request));
}

fn verify_desktop_definitions(render: impl Fn(&ModelRequest) -> Value) {
    use desk_diagnose_core::{
        ai_agent::{
            ai_agent_provider_registry_ref, build_ai_agent_system_message,
            scope_disclosed_instructions,
        },
        model_profile::ModelUseCase,
        prompt_cache::wire_context_bytes,
        ui_model_ids,
    };
    for multiple in [false, true] {
        let mut request = ModelRequest::text_only(
            vec![ChatMessage::text(
                "owner",
                ChatRole::User,
                "Inspect a device",
            )],
            ResponseFormatSpec::None,
        );
        request.tools = desk_diagnose_core::result_model_ids::test_fixtures::request_device_tools(
            &[
                "execute_ui_actions",
                "send_background_input",
                "read_text_file",
                "browser_take_snapshot",
                "inspect_desktop_ui",
                "read_system_info",
            ],
            multiple,
        );
        let body = render(&request);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), request.tools.len());
        for item in tools {
            let def = item.get("function").unwrap_or(item);
            let schema = def.get("input_schema").unwrap_or(&def["parameters"]);
            let name = def["name"].as_str().unwrap();
            assert_eq!(
                schema["properties"].get("target_ref").is_some(),
                matches!(name, "inspect_desktop_ui" | "read_system_info"),
                "{name}"
            );
            assert_eq!(
                schema["required"]
                    .as_array()
                    .is_some_and(|fields| fields.contains(&json!("target_ref"))),
                multiple && name == "read_system_info",
                "{name}"
            );
        }
    }
    for last in ["send_background_input", "preview_computer_action"] {
        let names = [
            "execute_ui_actions",
            "inspect_desktop_session",
            "inspect_desktop_ui",
            "launch_application",
            "list_applications",
            "read_current_screen",
            last,
        ];
        let mut system = build_ai_agent_system_message(None);
        scope_disclosed_instructions(&mut system, &names);
        let mut request = ModelRequest::text_only(
            vec![
                system,
                ChatMessage::text("owner", ChatRole::User, "Inspect the current window"),
            ],
            ResponseFormatSpec::None,
        );
        request.use_case = ModelUseCase::Agent;
        request.tool_choice = ToolChoice::Auto;
        request.tools = names
            .iter()
            .map(|name| {
                ai_agent_provider_registry_ref()
                    .capability_for_tool(name)
                    .unwrap()
                    .registered_tool()
                    .spec
            })
            .collect();
        let body = render(&request);
        assert_eq!(body, render(&request));
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), names.len());
        let expected = ui_model_ids::project_request(&request);
        assert!(
            !body["tools"]
                .to_string()
                .contains("x-canonical-omit-default")
        );
        for (item, spec) in tools.iter().zip(&expected.tools) {
            let definition = item.get("function").unwrap_or(item);
            assert_eq!(definition["name"], spec.name);
            assert_eq!(definition["description"], spec.description);
            assert_eq!(
                definition
                    .get("input_schema")
                    .unwrap_or(&definition["parameters"]),
                &spec.parameters_schema
            );
        }
        eprintln!(
            "desktop wire {last} context={} tools={}",
            wire_context_bytes(&body),
            body["tools"].to_string().len()
        );
    }
}
