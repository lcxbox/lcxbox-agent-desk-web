//! Content-free observations and explicit, source-bound thinking projection.
use crate::{
    chat::{ChatMessage, ChatRole, TokenUsage},
    replay::{ReplayCodec, ReplayDisposition, SourceContextKey},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderContextObservation {
    pub call_id: String,
    pub conversation_id: Option<String>,
    pub stale: bool,
    pub observed_at_unix_ms: i64,
    pub source_context_key: Option<SourceContextKey>,
    pub profile_revision: i64,
    pub input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cleared_thinking_turns: Option<u64>,
    pub cleared_input_tokens: Option<u64>,
    pub request_bytes: Option<u64>,
}

impl ProviderContextObservation {
    pub fn record_edits(&mut self, value: &Value) {
        let Some(edits) = value
            .pointer("/context_management/applied_edits")
            .and_then(Value::as_array)
        else {
            return;
        };
        let thinking: Vec<_> = edits
            .iter()
            .filter(|edit| edit["type"] == "clear_thinking_20251015")
            .collect();
        if thinking.is_empty() {
            return;
        }
        self.cleared_thinking_turns = thinking.iter().try_fold(0u64, |sum, edit| {
            sum.checked_add(edit["cleared_thinking_turns"].as_u64()?)
        });
        self.cleared_input_tokens = thinking.iter().try_fold(0u64, |sum, edit| {
            sum.checked_add(edit["cleared_input_tokens"].as_u64()?)
        });
    }

    pub fn with_usage(mut self, usage: TokenUsage, cache_write_applicable: bool) -> Self {
        self.input_tokens = normalized_input_tokens(usage, cache_write_applicable);
        self
    }
}

pub fn normalized_input_tokens(usage: TokenUsage, cache_write_applicable: bool) -> Option<u64> {
    let input = u64::try_from(usage.input_tokens?).ok()?;
    let read = if cache_write_applicable {
        u64::try_from(usage.cache_read_tokens?).ok()?
    } else {
        match usage.cache_read_tokens {
            Some(v) => u64::try_from(v).ok()?,
            None => 0,
        }
    };
    let write = if cache_write_applicable {
        u64::try_from(usage.cache_write_tokens?).ok()?
    } else {
        0
    };
    input.checked_add(read)?.checked_add(write)
}

pub fn project_replay(
    message: &mut ChatMessage,
    contract: crate::model_profile::ReasoningContract,
) {
    if contract == crate::model_profile::ReasoningContract::OpenaiChat
        && let Some(ReplayDisposition::Present { envelope }) = &message.replay_disposition
        && envelope.codec == ReplayCodec::OpenAiReasoningContent
    {
        message.replay_disposition = Some(ReplayDisposition::NotRequired {
            source_context_key: envelope.source_context_key.clone(),
        });
    }
}

/// Apply the same replay boundary during history sizing and final rendering.
/// Only the projected copy loses incompatible anchors.
pub fn project_response_replay(
    message: &mut ChatMessage,
    contract: crate::model_profile::ReasoningContract,
    source: Option<&SourceContextKey>,
    native: bool,
) {
    if let Some(ReplayDisposition::Present { envelope }) = &message.replay_disposition
        && envelope.codec == ReplayCodec::OpenAiResponsesItems
        && (source != Some(&envelope.source_context_key)
            || envelope.payload["contract"] != contract.as_str()
            || envelope.payload["native"] != native)
    {
        message.replay_disposition = None;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingPrefixState {
    pub bindings: BTreeMap<String, String>,
    pub invalidated: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingPrefixObservation {
    pub request_prefix: String,
    pub invalidated: BTreeSet<String>,
}

fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}
fn without_cache(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, value)| (key.clone(), without_cache(value)))
                .collect(),
        ),
        Value::Array(array) => Value::Array(array.iter().map(without_cache).collect()),
        _ => value.clone(),
    }
}
/// Explicit cache hints turn non-empty string content into one text block
/// after the pre-render check, so both encodings bind the same prefix.
fn canonical_content(value: &Value) -> Value {
    match value {
        Value::String(text) if !text.is_empty() => json!([{"type":"text","text":text}]),
        _ => without_cache(value),
    }
}

/// Compare the actual Messages layout, preserving valid earlier blocks and
/// removing only invalid completed thinking. Protected chains fail explicitly.
///
/// The returned binding covers what the response follows on the next request:
/// everything before the ephemeral runtime tail, which is rebuilt at the end
/// of every request.
pub fn project_anthropic_prefix(
    body: &mut Value,
    request: &crate::seam::ModelRequest,
    source: &SourceContextKey,
) -> Result<ThinkingPrefixObservation, crate::model_profile::ProfileError> {
    let state = request
        .thinking_prefix
        .as_ref()
        .cloned()
        .unwrap_or_default();
    let mut invalidated = state.invalidated.clone();
    let tools = without_cache(&body["tools"]);
    let (stable_tools, mut deferred) = crate::prompt_cache::DeferredDefinitions::split(&tools);
    let mut prefix = json!([source, canonical_content(&body["system"]), stable_tools, []]);
    let ids = crate::native_tools::message_groups(request);
    let mut runtime_tail = None;
    if let Some(messages) = body["messages"].as_array_mut() {
        for (index, message) in messages.iter_mut().enumerate() {
            let Some(original) = ids.get(index).and_then(|group| group.first()) else {
                continue;
            };
            if runtime_tail.is_none() && crate::runtime_context::is_runtime(original) {
                runtime_tail = Some(digest(&prefix));
            }
            let thinking = message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
                });
            let originally_thinking = has_thinking_replay(original);
            if (thinking || originally_thinking)
                && (invalidated.contains(&original.message_id)
                    || state.bindings.get(&original.message_id) != Some(&digest(&prefix)))
            {
                if request
                    .protected_replay_message_ids
                    .contains(&original.message_id)
                {
                    return Err(crate::model_profile::ProfileError::InvalidRequestOption(
                        "Anthropic thinking prefix changed inside a protected tool chain. Complete the chain with unchanged system instructions and tools before compressing or changing the request layout.".into()));
                }
                invalidated.insert(original.message_id.clone());
                if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                    blocks.retain(|block| {
                        !matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    });
                }
            }
            let mut message = without_cache(message);
            if let Some(content) = message.get_mut("content") {
                *content = canonical_content(content);
                if let Some(parts) = content.as_array_mut() {
                    for part in parts {
                        deferred.at_result(part);
                    }
                }
            }
            prefix[3].as_array_mut().unwrap().push(message);
        }
    }
    Ok(ThinkingPrefixObservation {
        request_prefix: runtime_tail.unwrap_or_else(|| digest(&prefix)),
        invalidated,
    })
}

/// Translate raw-history protections to agent messages, including tool groups.
pub fn protected_replay_ids(session: &crate::session::PersistedAgentSession) -> BTreeSet<String> {
    let protection = session.context_protection_set();
    let mut ids = protection.protected_message_ids.clone();
    let mut calls = protection.protected_tool_call_ids;
    for message in &session.conversation {
        if ids.contains(&message.message_id)
            && let Some(call) = &message.tool_call_id
        {
            calls.insert(call.clone());
        }
    }
    for message in &session.conversation {
        if message.role == ChatRole::Assistant
            && (ids.contains(&message.message_id)
                || message
                    .tool_calls
                    .iter()
                    .any(|call| calls.contains(&call.id)))
        {
            ids.insert(message.message_id.clone());
        }
    }
    ids
}

/// A protected thinking block binds every preceding message in the wire request.
pub(crate) fn thinking_chain_blocks_release(
    session: &crate::session::PersistedAgentSession,
    protection: &crate::model_context::ContextProtectionSet,
    portable_source: Option<&SourceContextKey>,
) -> bool {
    let mut protected_replay = None;
    session
        .conversation
        .iter()
        .enumerate()
        .any(|(index, message)| {
            if !has_thinking_replay(message)
                || portable_source.is_some_and(|source| {
                    message
                        .replay_disposition
                        .as_ref()
                        .and_then(ReplayDisposition::source_context_key)
                        != Some(source)
                })
            {
                return false;
            }
            let end = if message.tool_calls.is_empty() {
                index + 1
            } else {
                crate::model_context::tool_group_end(&session.conversation, index)
            };
            protection.protects_group(&session.conversation[index..end])
                || protected_replay
                    .get_or_insert_with(|| protected_replay_ids(session))
                    .contains(&message.message_id)
        })
}

fn has_thinking_replay(message: &ChatMessage) -> bool {
    matches!(&message.replay_disposition, Some(ReplayDisposition::Present { envelope })
        if envelope.codec == ReplayCodec::AnthropicContentBlocks &&
        envelope.payload.as_array().is_some_and(|blocks| blocks.iter().any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))))
}

/// Known invalid completed blocks are omitted only from the prepared copy.
pub fn project_known_invalid(message: &mut ChatMessage, state: &ThinkingPrefixState) {
    if state.invalidated.contains(&message.message_id)
        && let Some(ReplayDisposition::Present { envelope }) = &mut message.replay_disposition
        && envelope.codec == ReplayCodec::AnthropicContentBlocks
        && let Some(blocks) = envelope.payload.as_array_mut()
    {
        blocks.retain(|block| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_includes_cache_once_and_missing_counters_are_unknown() {
        let usage = TokenUsage {
            input_tokens: Some(10),
            cache_read_tokens: Some(90),
            cache_write_tokens: Some(20),
            output_tokens: Some(5),
        };
        assert_eq!(normalized_input_tokens(usage, false), Some(100));
        assert_eq!(normalized_input_tokens(usage, true), Some(120));
        assert_eq!(
            normalized_input_tokens(
                TokenUsage {
                    cache_read_tokens: None,
                    ..usage
                },
                true
            ),
            None
        );
        assert_eq!(
            normalized_input_tokens(
                TokenUsage {
                    input_tokens: Some(-1),
                    ..usage
                },
                false
            ),
            None
        );
    }
    #[test]
    fn clearing_is_an_observation_not_a_second_usage_subtraction() {
        let mut observation = ProviderContextObservation::default();
        observation.record_edits(&json!({"context_management":{"applied_edits":[{"type":"clear_thinking_20251015","cleared_thinking_turns":2,"cleared_input_tokens":500}]}}));
        assert_eq!(observation.cleared_input_tokens, Some(500));
        let observation = observation.with_usage(
            TokenUsage {
                input_tokens: Some(10),
                cache_read_tokens: Some(90),
                ..Default::default()
            },
            false,
        );
        assert_eq!(observation.input_tokens, Some(100));
    }

    fn source() -> SourceContextKey {
        SourceContextKey::derive(
            crate::model_profile::WireProtocol::AnthropicMessages,
            "connection",
            "model",
            "test",
        )
    }
    fn bound_message(id: &str, source: &SourceContextKey) -> ChatMessage {
        let mut message = ChatMessage::text(id, ChatRole::Assistant, "done");
        message.replay_disposition = Some(ReplayDisposition::Present {
            envelope: crate::replay::ProviderReplayEnvelope::new(
                ReplayCodec::AnthropicContentBlocks,
                source.clone(),
                json!([
                {"type":"thinking","thinking":"opaque reasoning","signature":"signed"},
                {"type":"text","text":"done"}]),
            ),
        });
        message
    }
    fn body(messages: Vec<Value>) -> Value {
        json!({"system":"stable","tools":[],"messages":messages})
    }

    #[test]
    fn a_protected_signed_sibling_binds_earlier_pages() {
        use crate::{chat::ToolCallRef, model_context::ContextProtectionSet};
        let mut session = crate::session::PersistedAgentSession::new(
            "s",
            "a",
            "d",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-01-01T00:00:00Z",
        );
        let mut signed = bound_message("signed", &source());
        signed.tool_calls = vec![ToolCallRef {
            id: "one".into(),
            name: "read".into(),
            arguments_json: "{}".into(),
        }];
        session.conversation.extend([
            signed,
            ChatMessage::tool_result("ready-event", "one", "done"),
            ChatMessage::text("after", ChatRole::Assistant, "done"),
        ]);
        let mut protection = ContextProtectionSet::default();
        assert!(!thinking_chain_blocks_release(&session, &protection, None));
        protection.protect_message("ready-event");
        assert!(thinking_chain_blocks_release(&session, &protection, None));
        let portable = SourceContextKey::derive(
            crate::model_profile::WireProtocol::OpenAiChatCompletions,
            "other",
            "model",
            "1",
        );
        assert!(!thinking_chain_blocks_release(
            &session,
            &protection,
            Some(&portable)
        ));
    }
    #[test]
    fn prefix_preserves_early_blocks_and_drops_only_invalid_completed_blocks() {
        let source = source();
        let user = ChatMessage::text("u", ChatRole::User, "question");
        let first = crate::seam::ModelRequest::text_only(
            vec![user.clone()],
            crate::prompt::ResponseFormatSpec::None,
        );
        let user_wire = json!({"role":"user","content":"question"});
        let binding =
            project_anthropic_prefix(&mut body(vec![user_wire.clone()]), &first, &source).unwrap();
        let agent = bound_message("a", &source);
        let replay = match &agent.replay_disposition {
            Some(ReplayDisposition::Present { envelope }) => envelope.payload.clone(),
            _ => unreachable!(),
        };
        let mut request = crate::seam::ModelRequest::text_only(
            vec![user, agent.clone()],
            crate::prompt::ResponseFormatSpec::None,
        );
        request.thinking_prefix = Some(ThinkingPrefixState {
            bindings: BTreeMap::from([("a".into(), binding.request_prefix)]),
            invalidated: BTreeSet::new(),
        });
        let wire = body(vec![
            user_wire,
            json!({"role":"assistant","content":replay}),
        ]);
        let mut valid = wire.clone();
        assert!(
            project_anthropic_prefix(&mut valid, &request, &source)
                .unwrap()
                .invalidated
                .is_empty()
        );
        assert_eq!(valid, wire);
        let mut changed = wire.clone();
        changed["system"] = json!("changed");
        let invalid = project_anthropic_prefix(&mut changed, &request, &source).unwrap();
        assert!(invalid.invalidated.contains("a"));
        assert_eq!(
            changed["messages"][1]["content"],
            json!([{"type":"text","text":"done"}])
        );
        // A second assembly pass retains the invalidation even after dropping blocks.
        assert!(
            project_anthropic_prefix(&mut changed, &request, &source)
                .unwrap()
                .invalidated
                .contains("a")
        );
        request.protected_replay_message_ids.insert("a".into());
        let mut changed = wire;
        changed["system"] = json!("changed");
        assert!(project_anthropic_prefix(&mut changed, &request, &source).is_err());
        assert_eq!(
            request.messages[1], agent,
            "opaque history must stay intact"
        );
    }
    /// Explicit cache hints rewrite string content into one text block after
    /// the binding check; the next turn still sees the string form.
    #[test]
    fn explicit_cache_blocks_bind_the_same_prefix_as_plain_strings() {
        let source = source();
        let user = ChatMessage::text("u", ChatRole::User, "question");
        let first = crate::seam::ModelRequest::text_only(
            vec![user.clone()],
            crate::prompt::ResponseFormatSpec::None,
        );
        let user_wire = json!({"role":"user","content":"question"});
        let mut sent = body(vec![user_wire.clone()]);
        crate::prompt_cache::apply_anthropic(
            &mut sent,
            &first,
            &json!({"prompt_cache":{"mode":"anthropic_explicit"}}),
        );
        assert!(sent["system"].is_array());
        let system_binding = project_anthropic_prefix(&mut sent, &first, &source)
            .unwrap()
            .request_prefix;
        // `cache_history` marks the last history message the same way.
        let mut cached_message = body(vec![json!({"role":"user","content":[
            {"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]})]);
        let message_binding = project_anthropic_prefix(&mut cached_message, &first, &source)
            .unwrap()
            .request_prefix;

        let agent = bound_message("a", &source);
        let Some(ReplayDisposition::Present { envelope }) = &agent.replay_disposition else {
            unreachable!()
        };
        let wire = body(vec![
            user_wire,
            json!({"role":"assistant","content":envelope.payload.clone()}),
        ]);
        for binding in [system_binding, message_binding] {
            let mut request = crate::seam::ModelRequest::text_only(
                vec![user.clone(), agent.clone()],
                crate::prompt::ResponseFormatSpec::None,
            );
            request.thinking_prefix = Some(ThinkingPrefixState {
                bindings: BTreeMap::from([("a".into(), binding)]),
                invalidated: BTreeSet::new(),
            });
            request.protected_replay_message_ids.insert("a".into());
            let mut next = wire.clone();
            let observation = project_anthropic_prefix(&mut next, &request, &source).unwrap();
            assert!(observation.invalidated.is_empty());
            assert_eq!(next, wire, "signed thinking stays in the request");
        }
    }
    #[test]
    fn replay_contract_and_cost_are_based_on_the_prepared_copy() {
        let source = source();
        let original = bound_message("a", &source);
        let mut prepared = original.clone();
        let mut state = ThinkingPrefixState::default();
        state.invalidated.insert("a".into());
        project_known_invalid(&mut prepared, &state);
        assert!(
            crate::trim::model_context_cost(&prepared) < crate::trim::model_context_cost(&original)
        );
        let expected =
            crate::token_estimate::estimate_value_tokens(&json!([{"type":"text","text":"done"}]))
                .saturating_add(crate::token_estimate::MESSAGE_FRAME_TOKENS);
        assert_eq!(crate::trim::model_context_cost(&prepared), expected);
        let mut openai = original.clone();
        openai.replay_disposition = Some(ReplayDisposition::Present {
            envelope: crate::replay::ProviderReplayEnvelope::new(
                ReplayCodec::OpenAiReasoningContent,
                source.clone(),
                json!("reasoning"),
            ),
        });
        let mut standard = openai.clone();
        project_replay(
            &mut standard,
            crate::model_profile::ReasoningContract::OpenaiChat,
        );
        assert!(matches!(
            standard.replay_disposition,
            Some(ReplayDisposition::NotRequired { .. })
        ));
        project_replay(
            &mut openai,
            crate::model_profile::ReasoningContract::DeepseekChat,
        );
        assert!(matches!(
            openai.replay_disposition,
            Some(ReplayDisposition::Present { .. })
        ));
    }
}
