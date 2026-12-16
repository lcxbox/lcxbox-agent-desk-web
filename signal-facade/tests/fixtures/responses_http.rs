// Exercise the real HTTP client, SSE framing, adapter and diagnostic exit.
async fn respond(status: u16, kind: &str, data: String) -> (Result<ModelTurn, AgentError>, Value) {
    let response = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nRetry-After: 1\r\nConnection: close\r\n\r\n{data}",
        data.len()
    );
    let (url, raw) = subagent_projection::capture_http(response, true).await;
    let request = subagent_projection::request(false);
    let result = send(url, request).await;
    (result, raw.await.unwrap())
}

#[actix_web::test]
async fn responses_http_sse_and_seen_task_projection() {
    let event = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","id":"msg","content":[{"type":"output_text","text":"成功"}]}],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":70},"output_tokens":3}}});
    let (result,raw)=respond(200,"text/event-stream",format!("event: response.output_text.delta\r\ndata: {{\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":\"msg\",\"delta\":\"成\"}}\r\n\r\ndata: {event}\n\ndata: {event}\n\n")).await;
    let turn = result.unwrap();
    assert_eq!(turn.text, "成功");
    assert_eq!(turn.usage.input_tokens, Some(30));
    assert_eq!(turn.usage.cache_read_tokens, Some(70));
    assert_eq!(turn.provider_meta.seen_tasks.len(), 1);
    assert_eq!(raw["stream"], true);
    assert_eq!(raw["input"][2]["type"], "function_call_output");
    assert!(raw.get("messages").is_none());
    subagent_projection::check(&raw, false);
    let event = json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"function_call","arguments":"{"}],"usage":{"input_tokens":11,"output_tokens":20,"output_tokens_details":{"reasoning_tokens":20}}}});
    let (result, _) = respond(200, "text/event-stream", format!("data: {event}\n\n")).await;
    let turn = result.unwrap();
    assert_eq!(turn.stop_reason, StopReason::MaxTokens);
    assert_eq!(turn.usage.output_tokens, Some(20));
    assert!(turn.tool_calls.is_empty() && turn.provider_meta.replay.is_none());
    assert!(turn.provider_meta.reasoning_observed);
}

#[actix_web::test]
async fn responses_http_errors_never_reflect_provider_payloads() {
    let error = json!({"error":{"message":"tool_choice unsupported private-secret input_image encrypted_content","param":"tool_choice"}});
    let canonical_json = error.to_string();
    for (status, kind, data) in [
        (400, "application/json", canonical_json.clone()),
        (429, "application/json", error.to_string()),
        (400, "application/json", "private-secret".repeat(2048)),
        (400, "application/json", "{private-secret".into()),
        (200, "application/json", error.to_string()),
        (
            200,
            "text/event-stream",
            format!(
                "data: {}\n\n",
                json!({"type":"response.failed","response":error})
            ),
        ),
        (
            200,
            "text/event-stream",
            format!(
                "data: {}\n\n",
                json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"})
            ),
        ),
    ] {
        let canonical = status == 400 && data == canonical_json;
        let (result, _) = respond(status, kind, data).await;
        let failure = result.unwrap_err();
        assert!(
            !failure.message.contains("private-secret")
                && !failure.message.contains("input_image")
                && !failure.message.contains("encrypted_content")
        );
        if status == 400 {
            assert_eq!(failure.message.contains("tool_choice"), canonical);
            assert!(!failure.retryable);
        }
        if status == 429 {
            assert!(failure.retryable);
        }
    }
}

#[actix_web::test]
async fn responses_http_search_keeps_top_level_declarations_through_revocation_and_reload() {
    use desk_diagnose_core::{
        capability_disclosure::LOAD_CAPABILITY_DETAILS_TOOL_NAME as LOAD,
        chat::ToolSpec,
        native_tools::{LoadedTools, NativeTools},
    };
    let spec = |name: &str| ToolSpec {
        name: name.to_owned(),
        description: "Read a fixture".into(),
        parameters_schema: json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}),
    };
    let initial = std::iter::once(LOAD.to_owned())
        .chain((0..7).map(|index| format!("base_{index}")))
        .collect::<Vec<_>>();
    let names = (0..8)
        .map(|index| format!("extra_{index}"))
        .collect::<Vec<_>>();
    let mut request = ModelRequest::text_only(
        vec![
            ChatMessage::public_system("system", "stable"),
            ChatMessage::text("owner", ChatRole::User, "inspect"),
        ],
        ResponseFormatSpec::None,
    );
    request.tools = initial.iter().map(|name| spec(name)).collect();
    request.tools[0].parameters_schema = json!({"type":"object","properties":{"tool_names":{"type":"array","items":{"type":"string"}}},"required":["tool_names"]});
    request.native_tools = Some(Box::new(NativeTools {
        initial,
        ..Default::default()
    }));
    let replies=(0..5).map(|step|{
        let item=match step{
            0|3=>json!({"type":"tool_search_call","execution":"client","id":format!("ts_{step}"),"call_id":format!("load_{step}"),"arguments":{"tool_names":if step==0{names.clone()}else{vec![names[0].clone()]}}}),
            4=>json!({"type":"function_call","id":"fn","call_id":"invoke","name":names[0],"arguments":"{\"key\":\"concrete\"}"}),
            _=>json!({"type":"message","role":"assistant","id":format!("msg_{step}"),"content":[{"type":"output_text","text":"ready"}]}),
        };
        let event=json!({"type":"response.completed","response":{"status":"completed","output":[item]}});
        let data=format!("data: {event}\n\n");
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len())
    }).collect();
    let (url, raw) = subagent_projection::capture_rounds(replies, true).await;
    for step in 0..5 {
        let turn = send(url.clone(), request.clone()).await.unwrap();
        let replay = turn.provider_meta.replay.unwrap();
        request.pinned_source_context_key = replay.source_context_key().cloned();
        let assistant_id = format!("assistant_{step}");
        if step == 4 {
            assert_eq!(turn.tool_calls[0].name, names[0]);
            assert_eq!(turn.tool_calls[0].arguments_json, r#"{"key":"concrete"}"#);
            break;
        }
        if step == 0 || step == 3 {
            let call = turn.tool_calls[0].to_ref();
            assert_eq!(call.name, LOAD);
            let result_id = format!("result_{step}");
            request
                .messages
                .push(ChatMessage::agent_tool_calls_with_replay(
                    &assistant_id,
                    "",
                    vec![call.clone()],
                    replay,
                ));
            request
                .messages
                .push(ChatMessage::tool_result(&result_id, &call.id, "loaded"));
            let loaded = if step == 0 {
                names.clone()
            } else {
                vec![names[0].clone()]
            };
            request.tools.extend(loaded.iter().map(|name| spec(name)));
            request
                .native_tools
                .as_mut()
                .unwrap()
                .results
                .push(LoadedTools {
                    batch_id: assistant_id,
                    call_id: call.id,
                    message_id: result_id,
                    names: loaded,
                    guidance: String::new(),
                });
        } else {
            let mut assistant = ChatMessage::text(assistant_id, ChatRole::Assistant, turn.text);
            assistant.replay_disposition = Some(replay);
            request.messages.push(assistant);
            request.messages.push(ChatMessage::text(
                format!("owner_{step}"),
                ChatRole::User,
                "continue",
            ));
            if step == 1 {
                request.native_tools.as_mut().unwrap().results[0]
                    .names
                    .remove(0);
                request.tools.retain(|tool| tool.name != names[0]);
            }
        }
    }
    let bodies = raw.await.unwrap();
    for (step, expected) in [8, 16, 15, 15, 16].into_iter().enumerate() {
        let body = &bodies[step];
        assert_eq!(body["tools"], bodies[0]["tools"]);
        assert_eq!(body["tools"].as_array().unwrap().len(), 8);
        assert_eq!(body["tools"][0]["type"], "tool_search");
        let nested = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["tools"].as_array())
            .flatten()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(8 + nested.len(), expected);
        assert_eq!(nested.contains(&names[0].as_str()), matches!(step, 1 | 4));
        assert_eq!(
            nested.len(),
            nested
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        );
        if step == 3 {
            let prior = bodies[2]["input"].as_array().unwrap();
            assert_eq!(&body["input"].as_array().unwrap()[..prior.len()], prior);
        }
    }
}

#[actix_web::test]
async fn responses_http_terminal_does_not_wait_for_eof_and_invalid_utf8_cannot_dispatch() {
    use futures_util::StreamExt;
    for invalid in ["none", "arguments", "frame"] {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let event = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[
            {"type":"function_call","name":"read","arguments":r#"{"key":"marker"}"#,"call_id":"call"}
        ],"usage":{"input_tokens":4,"output_tokens":3}}});
        let mut payload = format!("data: {event}\n\ndata: {{").into_bytes();
        if invalid == "arguments" {
            let at = payload.windows(6).position(|w| w == b"marker").unwrap();
            payload[at] = 0xff;
        } else if invalid == "frame" {
            let mut created = b"event: \xff\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"other\"}}\n\n".to_vec();
            created.extend(payload);
            payload = created;
        }
        let server = actix_web::HttpServer::new(move || {
            let payload = payload.clone();
            actix_web::App::new().route(
                "/v1/responses",
                actix_web::web::post().to(move || {
                    let bytes = actix_web::web::Bytes::from(payload.clone());
                    async move {
                        // Leave the HTTP body open after the last complete SSE frame.
                        let frames =
                            futures_util::stream::once(
                                async move { Ok::<_, std::io::Error>(bytes) },
                            )
                            .chain(futures_util::stream::pending());
                        actix_web::HttpResponse::Ok()
                            .content_type("text/event-stream")
                            .streaming(frames)
                    }
                }),
            )
        })
        .workers(1)
        .disable_signals()
        .listen(listener)
        .unwrap()
        .run();
        let handle = server.handle();
        actix_web::rt::spawn(server);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send(
                format!("http://{address}/v1"),
                subagent_projection::request(false),
            ),
        )
        .await;
        crate::test_server::stop(&handle).await;
        let result = result.expect("a completed SSE event must not wait for HTTP EOF");
        if invalid != "none" {
            assert!(result.is_err());
        } else {
            let turn = result.unwrap();
            assert_eq!(turn.tool_calls[0].arguments_json, r#"{"key":"marker"}"#);
            assert_eq!(turn.usage.output_tokens, Some(3));
        }
    }
}
