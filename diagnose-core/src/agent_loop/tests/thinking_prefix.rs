use super::*;
use crate::replay::{ProviderReplayEnvelope, ReplayCodec};
use serde_json::{Value, json};

fn anthropic_source() -> SourceContextKey {
    SourceContextKey::derive(WireProtocol::AnthropicMessages, "anthropic", "model", "1")
}

/// Renders the Messages layout both hosts send, checks the prefix before and
/// after explicit cache hints, and records the send-side binding.
struct AnthropicPrefixModel {
    turns: RefCell<std::collections::VecDeque<ModelTurn>>,
    bodies: RefCell<Vec<Value>>,
    explicit_cache: bool,
}

impl AnthropicPrefixModel {
    fn render(request: &ModelRequest) -> Value {
        let mut system = String::new();
        let mut messages = Vec::new();
        for message in &request.messages {
            match message.role {
                ChatRole::System => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(&message.text);
                }
                ChatRole::Tool => messages.push(json!({"role":"user","content":[{
                    "type":"tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.text,
                }]})),
                ChatRole::Assistant => {
                    let content = match &message.replay_disposition {
                        Some(ReplayDisposition::Present { envelope })
                            if envelope.codec == ReplayCodec::AnthropicContentBlocks =>
                        {
                            envelope.payload.clone()
                        }
                        _ => json!(message.text),
                    };
                    messages.push(json!({"role":"assistant","content":content}));
                }
                _ => messages.push(json!({"role":"user","content":message.text})),
            }
        }
        let tools: Vec<_> = request
            .tools
            .iter()
            .map(|tool| json!({"name":tool.name,"description":tool.description,"input_schema":tool.parameters_schema}))
            .collect();
        json!({"system":system,"tools":tools,"messages":messages})
    }
}

#[async_trait(?Send)]
impl ModelSeam for AnthropicPrefixModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        let mut policy = crate::model_context::PinnedContextPolicy::new(
            anthropic_source(),
            1,
            TEST_MODEL_CONTEXT_BYTES,
        )
        .map_err(model_context_error)?;
        policy.anthropic_prefix_binding = true;
        Ok(policy)
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        let source = request.pinned_source_context_key.clone().unwrap();
        let failed = |error: crate::model_profile::ProfileError| AgentError {
            kind: desk_agent_protocol::AgentErrorKind::Internal,
            message: error.to_string(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        };
        let mut body = Self::render(&request);
        crate::thinking_context::project_anthropic_prefix(&mut body, &request, &source)
            .map_err(failed)?;
        let options = if self.explicit_cache {
            json!({"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}})
        } else {
            json!({})
        };
        crate::prompt_cache::apply_anthropic(&mut body, &request, &options);
        let prefix =
            crate::thinking_context::project_anthropic_prefix(&mut body, &request, &source)
                .map_err(failed)?;
        self.bodies.borrow_mut().push(body);
        let mut turn = self
            .turns
            .borrow_mut()
            .pop_front()
            .expect("a scripted turn");
        turn.provider_meta.thinking_prefix = Some(prefix);
        sink.on_text_delta(&turn.text);
        Ok(turn)
    }
}

fn signed(mut turn: ModelTurn, blocks: Value) -> ModelTurn {
    turn.provider_meta.replay = Some(ReplayDisposition::Present {
        envelope: ProviderReplayEnvelope::new(
            ReplayCodec::AnthropicContentBlocks,
            anthropic_source(),
            blocks,
        ),
    });
    turn
}

fn thinking(signature: &str) -> Value {
    json!({"type":"thinking","thinking":"private","signature":signature})
}

/// The AiAgent surface keeps ephemeral runtime context at the request tail.
/// A signed tool chain and a finished answer keep their thinking across steps
/// and turns, with and without explicit cache hints.
#[tokio::test]
async fn signed_thinking_survives_runtime_tail_across_steps_and_turns() {
    for explicit_cache in [false, true] {
        let mut seeded = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-06-20T00:00:00Z",
        );
        seeded.surface = AgentSessionSurface::AiAgent;
        seeded.input_revision = 1;
        seeded.latest_input_seq = 1;
        seeded.focus_epoch.input_revision = 1;
        let sess = MemSession {
            inner: RefCell::new(Some(seeded)),
            ..Default::default()
        };
        let model = AnthropicPrefixModel {
            turns: RefCell::new(
                [
                    signed(
                        tool_use("call-1", "sysinfo"),
                        json!([thinking("one"), {"type":"tool_use","id":"call-1","name":"sysinfo","input":{}}]),
                    ),
                    signed(
                        answer("first"),
                        json!([thinking("two"), {"type":"text","text":"first"}]),
                    ),
                    signed(
                        answer("second"),
                        json!([thinking("three"), {"type":"text","text":"second"}]),
                    ),
                ]
                .into(),
            ),
            bodies: RefCell::new(vec![]),
            explicit_cache,
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "os".into(),
        };
        let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let first = run_agent_turn(
            &deps(&sess, &model, &tools, &registry, &clock),
            claim(),
            ChatMessage::text("u1", ChatRole::User, "check the device"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(first, LoopOutcome::Answered("first".into()));
        let mut next = claim();
        next.turn_id = "turn-2".into();
        next.request_id = Some("req-2".into());
        let second = run_agent_turn(
            &deps(&sess, &model, &tools, &registry, &clock),
            next,
            ChatMessage::text("u2", ChatRole::User, "and now?"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(second, LoopOutcome::Answered("second".into()));

        let session = sess.inner.borrow().clone().unwrap();
        assert!(
            session.thinking_prefix.invalidated.is_empty(),
            "explicit_cache={explicit_cache}: {:?}",
            session.thinking_prefix.invalidated
        );
        let bodies = model.bodies.borrow();
        assert_eq!(bodies.len(), 3);
        let signatures = |body: &Value| -> Vec<String> {
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .filter(|block| block["type"] == "thinking")
                .map(|block| block["signature"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(signatures(&bodies[1]), ["one"]);
        assert_eq!(signatures(&bodies[2]), ["one", "two"]);
    }
}
