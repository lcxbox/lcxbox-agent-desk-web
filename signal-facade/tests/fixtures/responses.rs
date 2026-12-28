// Run the same projection and stream vectors against both host adapters.
fn source() -> SourceContextKey {
    SourceContextKey::derive(WireProtocol::OpenAiResponses, "conn", "id", "model")
}
fn profile(contract: ReasoningContract) -> ModelRequestProfile {
    ModelRequestProfile {
        reasoning_contract: contract,
        anthropic_prefix_binding: false,
        profile_schema_version: MODEL_PROFILE_SCHEMA_VERSION,
        request_options: json!({}),
        output_limit_field: OutputLimitField::MaxOutputTokens,
        runtime_max_output_tokens: 4096,
        max_context_tokens: 131072,
        profile_revision: 1,
    }
}
fn body(request: &ModelRequest, contract: ReasoningContract) -> Value {
    render(
        request,
        "model",
        &profile(contract),
        PositiveOutputLimit::new(1000).unwrap(),
    )
    .unwrap()
}
fn tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: "operational tool".into(),
        parameters_schema: json!({"type":"object","properties":{"optional":{"type":"string"}}}),
    }
}
fn completed(output: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":120}}})
}
fn message(text: &str) -> Value {
    json!({"type":"message","id":"msg","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]})
}
fn call() -> Value {
    json!({"type":"function_call","id":"fc","call_id":"same","name":"read","arguments":"{}"})
}
fn search() -> Value {
    json!({"type":"tool_search_call","id":"ts","call_id":"same","execution":"client","arguments":{"tool_names":["new_read"]}})
}
fn mixed_request() -> ModelRequest {
    let mut request = ModelRequest::text_only(
        vec![
            ChatMessage::public_system("s", "stable policy"),
            ChatMessage::text("u", ChatRole::User, "check")
                .with_image("data:image/png;base64,YQ=="),
        ],
        ResponseFormatSpec::None,
    );
    request.tools = vec![tool("read"), tool(DISCOVERY), tool("new_read")];
    request.tool_choice = ToolChoice::Required;
    request.pinned_source_context_key = Some(source());
    request.native_tools = Some(Box::new(NativeTools {
        initial: vec!["read".into(), DISCOVERY.into()],
        ..Default::default()
    }));
    request
}

#[test]
fn responses_mixed_batches_preserve_order_and_do_not_duplicate_anchors() {
    for search_first in [true, false] {
        for loaded in [true, false] {
            let contract = ReasoningContract::OpenaiResponses;
            let mut request = mixed_request();
            let first = body(&request, contract);
            assert_eq!(first["instructions"], "stable policy");
            assert_eq!(first["input"][0]["content"][1]["type"], "input_image");
            assert_eq!(first["tools"].as_array().unwrap().len(), 2);
            assert_eq!(first["tools"][0]["strict"], false);
            assert!(first["tools"][0]["parameters"].get("required").is_none());
            assert_eq!(first["tools"][1]["type"], "tool_search");
            assert!(first["tools"][1].get("name").is_none());
            assert_eq!(first["tool_choice"], "required");
            assert_eq!(first["store"], false);
            assert_eq!(first["stream"], true);
            assert_eq!(first["max_output_tokens"], 1000);
            assert_eq!(first["include"][0], "reasoning.encrypted_content");
            let mut scan = Scan::new(source(), contract, true, &first);
            let (a, b) = if search_first {
                (search(), call())
            } else {
                (call(), search())
            };
            let output = json!([{"type":"reasoning","id":"r","summary":[],"encrypted_content":"protected"},message("开始"),a,b]);
            let mut done = completed(output);
            done["response"]["usage"]["output_tokens_details"] = json!({"reasoning_tokens":70});
            for _ in 0..2 {
                scan.apply(&done.to_string(), &mut NullTurnSink);
            }
            let mut turn = scan.finish().unwrap();
            assert_eq!(turn.usage.input_tokens, Some(200));
            assert_eq!(turn.usage.cache_read_tokens, Some(800));
            assert_eq!(turn.usage.output_tokens, Some(120));
            assert_eq!(turn.provider_meta.reasoning_tokens, Some(70));
            assert_eq!(turn.provider_meta.display_reasoning, None);
            assert_eq!(turn.tool_calls.len(), 2);
            desk_diagnose_core::tool_call_ids::make_unique(
                &mut turn,
                &BTreeSet::from(["same".to_owned()]),
            );
            let calls = turn
                .tool_calls
                .iter()
                .map(ToolCall::to_ref)
                .collect::<Vec<_>>();
            assert_ne!(calls[0].id, calls[1].id);
            let replay = turn.provider_meta.replay.unwrap();
            let mut session = desk_diagnose_core::session::PersistedAgentSession::subagent_for_test(
                "agent",
                "owner",
                "device",
                "parent",
                &[],
            );
            session
                .conversation
                .push(ChatMessage::agent_tool_calls_with_replay(
                    "a",
                    turn.text,
                    calls.clone(),
                    replay,
                ));
            let resumed = desk_diagnose_core::session::PersistedAgentSession::decode_json(
                &session.encode_json_for_storage().unwrap(),
            )
            .unwrap();
            request.messages.extend(resumed.conversation);
            for (i, call) in calls.iter().enumerate() {
                let id = format!("tool-{i}");
                let mut result = ChatMessage::tool_result(&id, &call.id, "receipt");
                if call.name == DISCOVERY {
                    request
                        .native_tools
                        .as_mut()
                        .unwrap()
                        .results
                        .push(LoadedTools {
                            batch_id: "a".into(),
                            message_id: id,
                            call_id: call.id.clone(),
                            names: if loaded {
                                vec!["new_read".into()]
                            } else {
                                vec![]
                            },
                            guidance: "trusted detail".into(),
                        });
                } else {
                    result = result.with_image("data:image/png;base64,Yg==");
                }
                request.messages.push(result);
            }
            request.messages.insert(
                4,
                ChatMessage::text("interjection", ChatRole::User, "new owner input"),
            );
            let second = body(&request, contract);
            let mut delta = request.clone();
            delta.messages.drain(..2);
            delta.native_tools.as_mut().unwrap().initial.clear();
            let added = native_batch_tokens(&delta).unwrap();
            use desk_diagnose_core::token_estimate::estimate_value_tokens;
            let diff = estimate_value_tokens(&second) - estimate_value_tokens(&first);
            assert!(
                added.abs_diff(diff) <= 1,
                "added={added} diff={diff}"
            );
            let Some(ReplayDisposition::Present { envelope }) =
                &mut delta.messages[0].replay_disposition
            else {
                panic!("missing replay");
            };
            envelope.payload["items"][0]["encrypted_content"] = json!("x".repeat(4096));
            let grown = native_batch_tokens(&delta).unwrap();
            let expected_growth = (4096 - "protected".len()) / 4;
            assert!(
                grown.abs_diff(added + expected_growth) <= 1,
                "grown={grown} added={added} expected_growth={expected_growth}"
            );
            assert_eq!(first["tools"], second["tools"]);
            let items = second["input"].as_array().unwrap();
            assert_eq!(items[1]["encrypted_content"], "protected");
            assert_eq!(items[2]["content"][0]["text"], "开始");
            assert!(!second.to_string().contains("original_call_id"));
            assert_eq!(items[7]["role"], "user");
            assert_eq!(items[8]["role"], "system");
            assert_eq!(items[9]["content"], "new owner input");
            for (i, call) in calls.iter().enumerate() {
                let command = &items[3 + i];
                let result = &items[5 + i];
                assert_eq!(command["call_id"], call.id);
                assert_eq!(result["call_id"], call.id);
                if call.name == DISCOVERY {
                    assert_eq!(command["id"], "ts");
                    assert!(command["arguments"].is_object());
                    assert_eq!(result["type"], "tool_search_output");
                    assert_eq!(
                        result["tools"].as_array().unwrap().len(),
                        usize::from(loaded)
                    );
                } else {
                    assert_eq!(command["id"], "fc");
                    assert_eq!(command["arguments"], "{}");
                    assert_eq!(result["type"], "function_call_output");
                    assert_eq!(result["output"][1]["type"], "input_image");
                }
            }
            let wire = wire_results(&second).collect::<Vec<_>>();
            assert_eq!(wire[0].0, calls[0].id);
            assert_eq!(wire[1].0, calls[1].id);
            let mut other = request.clone();
            other.native_tools = None;
            let alternate = body(&other, contract).to_string();
            assert!(!alternate.contains("protected") && !alternate.contains("tool_search_call"));
            let alternate = body(&request, ReasoningContract::DeepseekResponses);
            assert!(!alternate.to_string().contains("protected"));
            request.pinned_source_context_key = None;
            assert!(!body(&request, contract).to_string().contains("protected"));
        }
    }
}

#[derive(Default)]
struct Collector {
    view: String,
    reasoning: String,
}
impl TurnSink for Collector {
    fn on_text_delta(&mut self, v: &str) {
        self.view.push_str(v);
    }
    fn on_reasoning_delta(&mut self, v: &str) {
        self.reasoning.push_str(v);
    }
}

#[test]
fn responses_interleaved_deltas_are_never_concatenated_with_snapshots() {
    let contract = ReasoningContract::DeepseekResponses;
    let mut scan = Scan::new(source(), contract, false, &json!({}));
    let mut sink = Collector::default();
    let reasoning =
        json!({"type":"reasoning","id":"r","content":[{"type":"reasoning_text","text":"分析"}]});
    for event in [
        json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc","type":"function_call","call_id":"same","name":"read"}}),
        json!({"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc","delta":"{"}),
        json!({"type":"response.reasoning_text.delta","output_index":0,"content_index":0,"item_id":"r","delta":"分析"}),
        json!({"type":"response.output_text.delta","output_index":1,"content_index":0,"item_id":"msg","delta":"你好"}),
        json!({"type":"response.function_call_arguments.done","output_index":2,"item_id":"fc","arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":message("你好")}),
        completed(json!([reasoning, message("你好"), call()])),
    ] {
        scan.apply(&event.to_string(), &mut sink);
    }
    let turn = scan.finish().unwrap();
    assert_eq!(turn.text, sink.view);
    assert_eq!(
        turn.provider_meta.display_reasoning.as_deref(),
        Some(sink.reasoning.as_str())
    );
    assert_eq!(turn.tool_calls.len(), 1);
    let assistant = ChatMessage::agent_tool_calls_with_replay(
        "a",
        turn.text,
        turn.tool_calls.iter().map(ToolCall::to_ref).collect(),
        turn.provider_meta.replay.unwrap(),
    );
    let mut request =
        ModelRequest::text_only(vec![assistant.clone()], ResponseFormatSpec::JsonObject);
    request.pinned_source_context_key = Some(source());
    let second = body(&request, contract);
    assert_eq!(second["input"][0], reasoning);
    assert_eq!(second["text"]["format"]["type"], "json_object");
    assert!(second.get("store").is_none());
    assert_eq!(
        desk_diagnose_core::trim::model_context_cost(&assistant),
        desk_diagnose_core::token_estimate::estimate_serialized_tokens(&second["input"])
            .unwrap()
            .saturating_add(desk_diagnose_core::token_estimate::MESSAGE_FRAME_TOKENS)
    );
}

#[test]
fn responses_reject_unpaired_calls_unknown_tools_and_incomplete_items() {
    let request = mixed_request();
    let contract = ReasoningContract::OpenaiResponses;
    let offered = body(&request, contract);
    for event in [
        json!({"type":"response.failed","response":{"error":{"message":"sk-secret"}}}),
        json!({"type":"error","message":"input_image private"}),
        json!({"type":"response.output_item.done","item":call(),"output_index":0}),
        completed(json!([{"type":"reasoning","summary":[]} ,call()])),
        completed(json!([{"type":"web_search_call"}])),
        completed(
            json!([{"type":"tool_search_call","execution":"server","call_id":"x","arguments":{}}]),
        ),
        completed(
            json!([{"type":"function_call","call_id":"1","name":DISCOVERY,"arguments":"{}"}]),
        ),
        completed(json!([{"type":"function_call","name":"read","arguments":"{}"}])),
        completed(
            json!([{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"no"}]},call()]),
        ),
        completed(json!([call(), call()])),
    ] {
        let mut scan = Scan::new(source(), contract, true, &offered);
        scan.apply(&event.to_string(), &mut NullTurnSink);
        assert!(scan.finish().is_err());
    }
    let mut scan = Scan::new(source(), contract, true, &json!({}));
    scan.apply(&completed(json!([search()])).to_string(), &mut NullTurnSink);
    assert!(scan.finish().is_err());
    let mut scan = Scan::new(source(), contract, true, &offered);
    scan.apply(
        r#"{"type":"response.output_text.delta","item_id":"other","output_index":0,"delta":"x"}"#,
        &mut NullTurnSink,
    );
    scan.apply(
        &completed(json!([message("x")])).to_string(),
        &mut NullTurnSink,
    );
    assert!(scan.finish().is_err());
}

#[test]
fn responses_incomplete_preserves_observed_usage_without_a_dispatchable_turn() {
    for read in [json!(1234), Value::Null] {
        let mut scan = Scan::new(
            source(),
            ReasoningContract::DeepseekResponses,
            false,
            &json!({}),
        );
        let event = json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"reasoning"},message("partial"),{"type":"function_call","arguments":"{"}],"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":read},"output_tokens":120}}});
        scan.apply(&event.to_string(), &mut NullTurnSink);
        let turn = scan.finish().unwrap();
        assert_eq!(turn.stop_reason, StopReason::MaxTokens);
        assert_eq!(turn.text, "partial");
        assert!(turn.provider_meta.reasoning_observed);
        assert!(turn.tool_calls.is_empty() && turn.provider_meta.replay.is_none());
        assert_eq!(turn.usage.input_tokens, Some(1000));
        assert_eq!(turn.usage.cache_read_tokens, None);
        assert_eq!(turn.usage.output_tokens, Some(120));
    }
}

#[test]
fn responses_multiple_searches_are_append_only_until_revoked() {
    let mut request = mixed_request();
    let contract = ReasoningContract::DeepseekResponses;
    let mut previous = body(&request, contract);
    let mut issued = BTreeSet::new();
    for (step, tool_name) in ["new_read", "new_read", "additional_read"]
        .into_iter()
        .enumerate()
    {
        let mut scan = Scan::new(source(), contract, true, &previous);
        let mut next = search();
        next["id"] = json!(format!("search-{step}"));
        next["arguments"]["tool_names"] = json!([tool_name]);
        scan.apply(&completed(json!([next])).to_string(), &mut NullTurnSink);
        let mut turn = scan.finish().unwrap();
        desk_diagnose_core::tool_call_ids::make_unique(&mut turn, &issued);
        let call = turn.tool_calls[0].to_ref();
        assert!(issued.insert(call.id.clone()));
        let assistant_id = format!("assistant-{step}");
        let result_id = format!("result-{step}");
        request
            .messages
            .push(ChatMessage::agent_tool_calls_with_replay(
                &assistant_id,
                "",
                vec![call.clone()],
                turn.provider_meta.replay.unwrap(),
            ));
        request
            .messages
            .push(ChatMessage::tool_result(&result_id, &call.id, "receipt"));
        if step == 2 {
            request.tools.push(tool(tool_name));
        }
        if step != 1 {
            request
                .native_tools
                .as_mut()
                .unwrap()
                .results
                .push(LoadedTools {
                    batch_id: assistant_id,
                    call_id: call.id.clone(),
                    message_id: result_id,
                    names: vec![tool_name.into()],
                    guidance: String::new(),
                });
        }
        let current = body(&request, contract);
        assert_eq!(current["tools"], previous["tools"]);
        let prior = previous["input"].as_array().unwrap();
        let items = current["input"].as_array().unwrap();
        assert_eq!(&items[..prior.len()], prior.as_slice());
        let result = &items[prior.len() + 1];
        assert_eq!(result["call_id"], call.id);
        assert_eq!(
            result["tools"].as_array().unwrap().len(),
            usize::from(step != 1)
        );
        if step != 1 {
            assert_eq!(result["tools"][0]["name"], tool_name);
        }
        assert_eq!(body(&request, contract), current);
        previous = current;
    }
    request.tools.retain(|tool| tool.name != "new_read");
    request.native_tools.as_mut().unwrap().results.remove(0);
    let revoked = body(&request, contract);
    assert_eq!(revoked["input"][2]["tools"], json!([]));
    assert_eq!(revoked["input"][8]["tools"][0]["name"], "additional_read");
    let mut next_call = call();
    next_call["name"] = json!("additional_read");
    next_call["call_id"] = json!("actual");
    let mut scan = Scan::new(source(), contract, true, &revoked);
    scan.apply(
        &completed(json!([next_call])).to_string(),
        &mut NullTurnSink,
    );
    let turn = scan.finish().unwrap();
    request
        .messages
        .push(ChatMessage::agent_tool_calls_with_replay(
            "last",
            "",
            vec![turn.tool_calls[0].to_ref()],
            turn.provider_meta.replay.unwrap(),
        ));
    request
        .messages
        .push(ChatMessage::tool_result("real-result", "actual", "done"));
    let current = body(&request, contract);
    let last = current["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["type"], "function_call_output");
    assert_eq!(last["call_id"], "actual");
}

#[test]
fn responses_failure_labels_preserve_usage_and_reject_conflicting_snapshots() {
    for (event, request, output) in [
        (
            json!({"type":"response.failed","response":{"error":{"message":"private"},"usage":{"input_tokens":11}}}),
            RequestOutcome::ProviderError,
            OutputOutcome::NotEvaluated,
        ),
        (
            json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"usage":{"input_tokens":11}}}),
            RequestOutcome::Returned,
            OutputOutcome::OutputTruncated,
        ),
        (
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"private"}]},call()],"usage":{"input_tokens":11}}}),
            RequestOutcome::Returned,
            OutputOutcome::InvalidProtocol,
        ),
    ] {
        let mut scan = Scan::new(source(), ReasoningContract::Conservative, false, &json!({}));
        scan.apply(&event.to_string(), &mut NullTurnSink);
        let failure = scan.finish().unwrap_err();
        assert_eq!(failure.request, request);
        assert_eq!(failure.output, output);
        assert_eq!(failure.usage.input_tokens, Some(11));
        assert!(!format!("{failure:?}").contains("private"));
    }
    for status in [json!("failed"), Value::Null] {
        let mut scan = Scan::new(source(), ReasoningContract::Conservative, false, &json!({}));
        let mut event = completed(json!([call()]));
        event["response"]["status"] = status;
        scan.apply(&event.to_string(), &mut NullTurnSink);
        assert_eq!(scan.finish().unwrap_err().usage, TokenUsage::default());
    }
    let mut scan = Scan::new(source(), ReasoningContract::Conservative, false, &json!({}));
    scan.apply(&json!({"type":"response.output_text.done","item_id":"msg","output_index":0,"content_index":0,"text":"prefix"}).to_string(),&mut NullTurnSink);
    scan.apply(
        &completed(json!([message("prefix different")])).to_string(),
        &mut NullTurnSink,
    );
    assert_eq!(
        scan.finish().unwrap_err().output,
        OutputOutcome::InvalidProtocol
    );
}

#[test]
fn responses_first_content_includes_terminal_only_text_not_empty_snapshots() {
    for text in ["", "corrected"] {
        let mut scan = Scan::new(
            source(),
            ReasoningContract::DeepseekResponses,
            false,
            &json!({}),
        );
        scan.apply(
            &completed(json!([message(text)])).to_string(),
            &mut NullTurnSink,
        );
        assert_eq!(scan.observed, !text.is_empty());
        assert_eq!(scan.finish().unwrap().text, text);
    }
    let missing = Scan::new(
        source(),
        ReasoningContract::DeepseekResponses,
        false,
        &json!({}),
    )
    .finish()
    .unwrap_err();
    assert_eq!(missing.request, RequestOutcome::StreamError);
    assert_eq!(missing.output, OutputOutcome::NotEvaluated);
}

#[test]
fn responses_bind_all_explicit_response_ids_before_accepting_calls_or_usage() {
    for conflict in ["created", "progress", "item", "terminal", "none"] {
        let mut scan = Scan::new(source(), ReasoningContract::Conservative, false, &json!({}));
        let id = |stage| {
            if stage == conflict {
                "other"
            } else {
                "trusted"
            }
        };
        let mut terminal = completed(json!([call()]));
        terminal["response"]["id"] = json!(id("terminal"));
        for event in [
            json!({"type":"response.created","response":{"id":id("created")}}),
            json!({"type":"response.in_progress","response":{"id":id("progress")}}),
            json!({"type":"response.output_item.done","output_index":0,"response_id":id("item"),"item":call()}),
            terminal,
        ] {
            scan.apply(&event.to_string(), &mut NullTurnSink);
        }
        assert!(scan.finished());
        if conflict == "none" {
            assert_eq!(scan.finish().unwrap().tool_calls.len(), 1);
        } else {
            assert_eq!(scan.finish().unwrap_err().usage, TokenUsage::default());
        }
    }
}

mod receipt_trials {
    use super::*;
    include!("responses_trial_tests.rs");
}

#[test]
fn responses_summary_streams_backfills_done_suffix_and_flags_out_of_order_conflict() {
    struct ReasoningCollector(String);
    impl TurnSink for ReasoningCollector {
        fn on_text_delta(&mut self, _delta: &str) {}
        fn on_reasoning_delta(&mut self, delta: &str) {
            self.0.push_str(delta);
        }
    }

    let mut scan = Scan::new(
        source(),
        ReasoningContract::OpenaiResponses,
        false,
        &json!({}),
    );
    let mut sink = ReasoningCollector(String::new());
    for event in [
        json!({"type":"response.reasoning_summary_part.added","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"first "}),
        json!({"type":"response.reasoning_summary_text.done","output_index":0,"summary_index":0,"text":"first tail"}),
        json!({"type":"response.reasoning_summary_part.added","output_index":0,"summary_index":1,"part":{"type":"summary_text","text":""}}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":1,"delta":"second"}),
        json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"reasoning","id":"r1","encrypted_content":"enc","summary":[
                {"type":"summary_text","text":"first tail"},
                {"type":"summary_text","text":"second"}
            ]},
            message("done")
        ],"usage":{"input_tokens":5,"output_tokens":3}}}),
    ] {
        scan.apply(&event.to_string(), &mut sink);
    }
    assert!(scan.observed);
    let turn = scan.finish().unwrap();
    assert!(!turn.provider_meta.reasoning_projection_conflict);
    assert_eq!(sink.0, "first tail\nsecond");
    assert_eq!(
        turn.provider_meta.display_reasoning.as_deref(),
        Some("first tail\nsecond")
    );
    assert!(has_content(&json!({
        "type":"reasoning",
        "summary":[{"type":"summary_text","text":"ok"}]
    })));

    // Out-of-order summary segments set reasoning_projection_conflict.
    let mut ooo = Scan::new(
        source(),
        ReasoningContract::OpenaiResponses,
        false,
        &json!({}),
    );
    let mut ooo_sink = ReasoningCollector(String::new());
    for event in [
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":1,"delta":"later"}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"earlier"}),
        json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"reasoning","id":"r2","encrypted_content":"enc","summary":[
                {"type":"summary_text","text":"earlier"},
                {"type":"summary_text","text":"later"}
            ]},
            message("done")
        ],"usage":{"input_tokens":5,"output_tokens":3}}}),
    ] {
        ooo.apply(&event.to_string(), &mut ooo_sink);
    }
    let ooo_turn = ooo.finish().unwrap();
    assert!(ooo_turn.provider_meta.reasoning_projection_conflict);
    assert_eq!(ooo_sink.0, "later");
}
