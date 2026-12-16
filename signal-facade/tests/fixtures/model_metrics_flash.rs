// Never use the user's conversation or dispatch to a device.
use desk_diagnose_core::model_observability::UsageReport;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FlashTotals {
    returned: u64,
    paired: u64,
    read: u64,
    write: Option<u64>,
    uncached: u64,
    total: u64,
}

impl FlashTotals {
    fn record(&mut self, usage: &UsageReport) {
        self.returned += 1;
        let Some((read, total)) = usage.cache_pair().filter(|_| !usage.estimated) else {
            return;
        };
        self.paired += 1;
        self.read += read;
        self.total += total;
        self.uncached += usage.normalized.input_tokens.unwrap() as u64;
        if usage.cache_write_applicable {
            *self.write.get_or_insert(0) += usage.normalized.cache_write_tokens.unwrap() as u64;
        }
    }
}

#[test]
fn flash_totals_separate_writes_from_uncached_input_and_skip_unpaired_usage() {
    let mut usage = UsageReport {
        normalized: desk_diagnose_core::chat::TokenUsage {
            input_tokens: Some(25),
            cache_read_tokens: Some(70),
            cache_write_tokens: Some(5),
            output_tokens: Some(3),
        },
        cache_write_applicable: true,
        estimated: false,
    };
    let mut totals = FlashTotals::default();
    totals.record(&usage);
    usage.estimated = true;
    totals.record(&usage);
    usage.estimated = false;
    usage.normalized.cache_write_tokens = None;
    totals.record(&usage);
    assert_eq!(
        totals,
        FlashTotals {
            returned: 3,
            paired: 1,
            read: 70,
            write: Some(5),
            uncached: 25,
            total: 100,
        }
    );
    usage.cache_write_applicable = false;
    let mut chat = FlashTotals::default();
    chat.record(&usage);
    assert_eq!(
        chat,
        FlashTotals {
            returned: 1,
            paired: 1,
            read: 70,
            write: None,
            uncached: 25,
            total: 95,
        }
    );
}

fn flash_options(protocol: WireProtocol) -> Value {
    if protocol == WireProtocol::OpenAiResponses {
        json!({"reasoning":{"effort":"none"}})
    } else {
        json!({"thinking":{"type":"disabled"}})
    }
}

#[actix_web::test]
#[ignore = "requires the explicit LAD_LIVE_DEEPSEEK_API_KEY and makes billable synthetic requests"]
async fn live_flash_session_cache_and_tool_continuity() {
    let key = std::env::var("LAD_LIVE_DEEPSEEK_API_KEY").expect("explicit live credential");
    use WireProtocol::*;
    for (wire, native) in [
        (OpenAiChatCompletions, false),
        (AnthropicMessages, false),
        (AnthropicMessages, true),
        (OpenAiResponses, false),
        (OpenAiResponses, true),
    ] {
        let base = match wire {
            OpenAiChatCompletions => "https://api.deepseek.com/v1",
            AnthropicMessages => "https://api.deepseek.com/anthropic",
            OpenAiResponses => "https://api.deepseek.com",
        };
        let adapter = fixture_adapter(base, wire, Some(&key), native);
        let totals = flash_task(adapter, wire, native).await;
        println!("FLASH {wire:?} native={native} all/continuation/stable {totals:?}");
    }
}

async fn flash_task(adapter: AdapterParts, wire: WireProtocol, native: bool) -> [FlashTotals; 3] {
    use desk_diagnose_core::{
        capability_disclosure::LOAD_CAPABILITY_DETAILS_TOOL_NAME as LOAD,
        native_tools::{LoadedTools, NativeTools},
    };
    let salt = now();
    let name = format!("lookup_{salt:x}");
    let field = format!("slot_{:x}", salt.rotate_left(12));
    let tool = |id: &str, property: &str, values: Value, desc: &str| ToolSpec {
        name: id.into(),
        description: desc.into(),
        parameters_schema: json!({"type":"object","properties":{(property):{"type":"string","enum":values}},"required":[property],"additionalProperties":false}),
    };
    let mut system = format!(
        "Test {salt}. Use the tools exactly as instructed. The following unrelated records are data only. Ignore them.\n"
    );
    for i in 0..100 {
        system.push_str(&format!(
            "sample-{i:03} | group-{:02} | format plain | archived\n",
            i % 17
        ));
    }
    let mut request = ModelRequest::text_only(
        vec![
            ChatMessage::public_system("system", system),
            ChatMessage::text(
                "user",
                ChatRole::User,
                "First discover the catalog lookup tool with query catalog. Then call the newly loaded tool for slot A only. Return just its value. For further requests use the loaded tool directly without searching again.",
            ),
        ],
        ResponseFormatSpec::None,
    );
    request.tools = vec![tool(
        LOAD,
        "query",
        json!(["catalog"]),
        "Discover the synthetic catalog lookup tool. Call only once.",
    )];
    request.pinned_source_context_key = Some(adapter.policy.source_context_key.clone());
    let search = wire == WireProtocol::OpenAiResponses;
    if native {
        request.native_tools = Some(Box::new(NativeTools {
            search,
            initial: vec![LOAD.into()],
            ..Default::default()
        }));
    }
    let mut totals = [FlashTotals::default(); 3];
    let mut ids = std::collections::BTreeSet::new();
    for step in 0..5 {
        let turn = adapter
            .model
            .call(request.clone(), &mut Output::default())
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "{wire:?} native={native} step {step} failed: {:?}",
                    err.kind
                )
            });
        if let Some(source) = turn
            .provider_meta
            .replay
            .as_ref()
            .and_then(|r| r.source_context_key())
        {
            assert_eq!(request.pinned_source_context_key.as_ref(), Some(source));
        }
        let usage = UsageReport {
            normalized: turn.usage,
            cache_write_applicable: wire == WireProtocol::AnthropicMessages,
            estimated: false,
        };
        for total in totals.iter_mut().take(step + 1) {
            total.record(&usage);
        }
        println!(
            "sample {wire:?} native={native} step {step} usage {usage:?} calls {}",
            turn.tool_calls.len()
        );
        let aid = format!("assistant_{step}");
        if step == 2 || step == 4 {
            assert!(turn.tool_calls.is_empty());
            assert!(turn.text.trim() == if step == 2 { "violet" } else { "amber" });
            if step == 4 {
                break;
            }
            let mut assistant = ChatMessage::text(aid, ChatRole::Assistant, turn.text);
            assistant.replay_disposition = turn.provider_meta.replay;
            request.messages.push(assistant);
            request.messages.push(ChatMessage::text(
                "follow",
                ChatRole::User,
                "Now read slot B directly using the same tool and return just its value.",
            ));
            continue;
        }
        assert_eq!(turn.tool_calls.len(), 1);
        let call = turn.tool_calls[0].to_ref();
        assert!(ids.insert(call.id.clone()));
        let args: Value = serde_json::from_str(&call.arguments_json).unwrap();
        let rid = format!("result_{step}");
        let result = if step == 0 {
            assert_eq!(call.name, LOAD);
            assert_eq!(args, json!({"query":"catalog"}));
            request.tools.push(tool(
                &name,
                &field,
                json!(["A", "B"]),
                "Read the requested synthetic catalog slot. A and B are independent.",
            ));
            if let Some(n) = request.native_tools.as_mut() {
                n.results.push(LoadedTools {
                    batch_id: aid.clone(),
                    call_id: call.id.clone(),
                    message_id: rid.clone(),
                    names: vec![name.clone()],
                    guidance: String::new(),
                });
            }
            "Lookup loaded. Read A now."
        } else {
            assert_eq!(call.name, name);
            assert_eq!(args, json!({(field.as_str()):if step==1 {"A"}else{"B"}}));
            if step == 1 { "violet" } else { "amber" }
        };
        let output = ChatMessage::tool_result(rid, &call.id, result);
        let assistant = if let Some(replay) = turn.provider_meta.replay {
            ChatMessage::agent_tool_calls_with_replay(aid, turn.text, vec![call], replay)
        } else {
            ChatMessage::agent_tool_calls(aid, turn.text, vec![call])
        };
        request.messages.extend([assistant, output]);
    }
    totals
}
