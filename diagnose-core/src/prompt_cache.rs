//! Explicit cache hints on final protocol blocks; never edits history or replay.
use crate::seam::ModelRequest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    #[default]
    ProviderDefault,
    AnthropicExplicit,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheOptions {
    #[serde(default)]
    pub mode: CacheMode,
    #[serde(default)]
    pub cache_history: bool,
}

/// String and block encodings carry identical text. Never annotate thinking.
fn mark_last(content: &mut Value) -> bool {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return false;
        }
        *content = json!([{"type":"text", "text":text}]);
    }
    let Some(blocks) = content.as_array_mut() else {
        return false;
    };
    for block in blocks.iter_mut().rev() {
        if matches!(
            block["type"].as_str(),
            Some("text" | "image" | "tool_use" | "tool_result")
        ) {
            if block["type"] == "text" && block["text"].as_str().is_none_or(str::is_empty) {
                continue;
            }
            block["cache_control"] = json!({"type":"ephemeral"});
            return true;
        }
    }
    false
}

pub fn apply_anthropic(body: &mut Value, request: &ModelRequest, options: &Value) {
    let Ok(options) = serde_json::from_value::<CacheOptions>(
        options.get("prompt_cache").cloned().unwrap_or(json!({})),
    ) else {
        return;
    };
    if options.mode != CacheMode::AnthropicExplicit {
        return;
    }
    if let Some(system) = body.get_mut("system") {
        mark_last(system);
    }
    if !options.cache_history {
        return;
    }
    // Mixed tool results share one wire message. Anchor to the actual block
    // preceding the first group that carries ephemeral runtime data.
    let Some(boundary) = crate::native_tools::message_groups(request)
        .iter()
        .position(|group| group.iter().any(|m| crate::runtime_context::is_runtime(m)))
    else {
        return;
    };
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages[..boundary].iter_mut().rev() {
            if let Some(content) = message.get_mut("content")
                && mark_last(content)
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ChatRole};
    use crate::prompt::ResponseFormatSpec;
    #[test]
    fn hints_stop_before_runtime_and_preserve_signed_thinking() {
        let request = ModelRequest::text_only(
            vec![
                ChatMessage::text("u", ChatRole::User, "question"),
                ChatMessage::text("a", ChatRole::Assistant, "answer"),
                ChatMessage::system_event(crate::runtime_context::MESSAGE_ID, "state"),
            ],
            ResponseFormatSpec::None,
        );
        let original = json!({"system":"rules","messages":[{"role":"user","content":"question"},{"role":"assistant","content":[{"type":"thinking","thinking":"private","signature":"signed"},{"type":"text","text":"answer"}]},{"role":"user","content":"state"}]});
        let mut body = original.clone();
        apply_anthropic(&mut body, &request, &json!({}));
        assert_eq!(body, original);
        apply_anthropic(
            &mut body,
            &request,
            &json!({"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}}),
        );
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body["messages"][1]["content"][1]
                .get("cache_control")
                .is_some()
        );
        assert_eq!(
            body["messages"][1]["content"][0],
            original["messages"][1]["content"][0]
        );
        assert_eq!(body["messages"][2], original["messages"][2]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeReason {
    Initial,
    ConnectionOrModel,
    RequestOptions,
    ToolDefinitions,
    StaticInstructions,
    HistoryProjection,
    UnknownProjectionChange,
    RuntimeOrAppend,
}

/// Content-free, replaceable metadata; the configured gateway secret is the MAC
/// key, so restarts and Manager instances agree without storing another secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireObservation {
    pub binding: String,
    pub source_binding: String,
    pub options_binding: String,
    pub tools_binding: String,
    pub tools_changed: Option<bool>,
    pub change_reason: ChangeReason,
    pub blocks: Vec<String>,
    pub anchor: Option<usize>,
    pub common_prefix_blocks: usize,
    pub response_digest: Option<String>,
}

/// Carry the exact body together with observations made on that projection.
/// Rendering, pure preparation and sending all use the same ordered operations.
#[derive(Default)]
pub struct ProjectedBody {
    pub body: Value,
    pub thinking_prefix: Option<crate::thinking_context::ThinkingPrefixObservation>,
    pub cache_projection: Option<WireObservation>,
}

impl From<Value> for ProjectedBody {
    fn from(body: Value) -> Self {
        Self {
            body,
            ..Self::default()
        }
    }
}

impl ProjectedBody {
    pub fn anthropic(
        mut body: Value,
        request: &ModelRequest,
        profile: &crate::model_profile::ModelRequestProfile,
        source: Option<&crate::replay::SourceContextKey>,
    ) -> Result<Self, crate::model_profile::ProfileError> {
        let thinking_prefix = source
            .filter(|_| profile.anthropic_prefix_binding)
            .map(|source| {
                crate::thinking_context::project_anthropic_prefix(&mut body, request, source)
            })
            .transpose()?;
        apply_anthropic(&mut body, request, &profile.request_options);
        Ok(Self {
            body,
            thinking_prefix,
            cache_projection: None,
        })
    }

    pub fn observed(
        mut self,
        request: &ModelRequest,
        key: &[u8],
        source: &crate::replay::SourceContextKey,
    ) -> Self {
        self.cache_projection = observe(
            &mut self.body,
            request.previous_cache_projection.as_ref(),
            key,
            source,
        );
        self
    }
}

struct MacWriter(hmac::Hmac<sha2::Sha256>);

impl std::io::Write for MacWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use hmac::Mac;
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn mac_json<T: serde::Serialize + ?Sized>(key: &[u8], value: &T) -> Option<String> {
    use hmac::Mac;
    let mut writer = MacWriter(
        hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC accepts any key length"),
    );
    writer.0.update(b"agent-cache-layout-v1\0");
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(format!("{:x}", writer.0.finalize().into_bytes()))
}

fn plain_block(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("cache_control");
    }
    value
}

/// In the comparison view a deferred definition first contributes to the
/// provider prefix at the result that introduces it. Never edit the wire body.
pub(crate) struct DeferredDefinitions<'a> {
    remaining: std::collections::BTreeMap<&'a str, &'a Value>,
}

impl<'a> DeferredDefinitions<'a> {
    pub(crate) fn split(tools: &'a Value) -> (Value, Self) {
        let mut remaining = std::collections::BTreeMap::new();
        let mut stable = tools.clone();
        if let Some(items) = tools.as_array() {
            for tool in items {
                if tool["defer_loading"] == true
                    && let Some(name) = tool["name"].as_str()
                {
                    remaining.insert(name, tool);
                }
            }
            if !remaining.is_empty()
                && let Some(values) = stable.as_array_mut()
            {
                values.retain(|tool| tool["defer_loading"] != true);
            }
        }
        (stable, Self { remaining })
    }
    pub(crate) fn at_result(&mut self, block: &mut Value) {
        if !self.remaining.is_empty()
            && block["type"] == "tool_result"
            && let Some(parts) = block.get_mut("content").and_then(Value::as_array_mut)
        {
            for part in parts {
                if part["type"] == "tool_reference"
                    && let Some(name) = part["tool_name"].as_str()
                    && let Some(definition) = self.remaining.remove(name)
                {
                    *part = json!([part, definition]);
                }
            }
        }
    }
}

/// Compare the final wire projection, including model/options, schema, roles,
/// replay and inline images. Never use message IDs as content identity.
pub fn observe(
    body: &mut Value,
    previous: Option<&WireObservation>,
    key: &[u8],
    source: &crate::replay::SourceContextKey,
) -> Option<WireObservation> {
    if key.is_empty() {
        return None;
    }
    let header = Value::Object(
        body.as_object()?
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "messages" | "input" | "instructions" | "system" | "tools"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let source_binding = mac_json(key, source)?;
    let options_binding = mac_json(key, &header)?;
    // The full declaration list may change while deferred definitions preserve the prefix.
    let tools_binding = mac_json(key, &body["tools"])?;
    let tools_changed = previous
        .filter(|old| old.source_binding == source_binding)
        .map(|old| old.tools_binding != tools_binding);
    let binding = mac_json(key, &(source, header))?;
    let mut blocks = Vec::new();
    let mut positions = Vec::new();
    let mut chain = binding.clone();
    let mut logical_position = 0usize;
    let mut anchor = None;
    let mut append = |value: Value, position: Option<(usize, usize, usize)>| {
        chain = mac_json(key, &(&chain, value)).expect("JSON is serializable");
        blocks.push(chain.clone());
        positions.push(position);
        blocks.len() - 1
    };
    let (stable_tools, mut deferred) = DeferredDefinitions::split(&body["tools"]);
    append(stable_tools, None);
    append(
        body.get("system")
            .or_else(|| body.get("instructions"))
            .map(|value| {
                if let Some(items) = value.as_array() {
                    Value::Array(items.iter().map(plain_block).collect())
                } else {
                    value.clone()
                }
            })
            .unwrap_or(Value::Null),
        None,
    );
    let responses = body.get("input").is_some();
    let messages = body[if responses { "input" } else { "messages" }].as_array()?;
    // Only Messages with explicit history hints move text between string and
    // block representations. Chat strings may carry other fields such as call IDs.
    let explicit_history = !responses
        && messages
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .any(|block| block.get("cache_control").is_some());
    for (message_index, message) in messages.iter().enumerate() {
        if responses {
            // Identity, item kind and the complete payload all participate in replay.
            append(message.clone(), None);
            continue;
        }
        let role = &message["role"];
        if let Some(items) = message["content"].as_array() {
            let mut previous_kind = "";
            for (block_index, block) in items.iter().enumerate() {
                let kind = block["type"].as_str().unwrap_or("");
                if !matches!(kind, "tool_use" | "tool_result") || kind != previous_kind {
                    logical_position += 1;
                }
                previous_kind = kind;
                let mut compared = plain_block(block);
                deferred.at_result(&mut compared);
                let index = append(
                    json!([role, compared]),
                    Some((message_index, block_index, logical_position)),
                );
                if block.get("cache_control").is_some() {
                    anchor = Some(index);
                }
            }
        } else if explicit_history && let Some(text) = message["content"].as_str() {
            logical_position += 1;
            append(
                json!([role, {"type":"text","text":text}]),
                Some((message_index, 0, logical_position)),
            );
        } else {
            logical_position += 1;
            append(message.clone(), None);
        }
    }
    // Metadata is expendable; unexpectedly large inputs do not grow durable state.
    if blocks.len() > 8192 {
        return None;
    }
    let common_prefix_blocks = previous
        .filter(|old| old.binding == binding)
        .map_or(0, |old| {
            blocks
                .iter()
                .zip(&old.blocks)
                .take_while(|(left, right)| left == right)
                .count()
        });
    if let Some((old_anchor, latest_anchor)) = previous.and_then(|old| old.anchor).zip(anchor)
        && old_anchor < common_prefix_blocks
        && old_anchor < latest_anchor
        && let (Some((mi, bi, old_position)), Some((_, _, new_position))) = (
            positions.get(old_anchor).copied().flatten(),
            positions.get(latest_anchor).copied().flatten(),
        )
        && new_position.saturating_sub(old_position) > 20
    {
        let content = &mut body["messages"][mi]["content"];
        if content.is_string() {
            mark_last(content);
        } else {
            content[bi]["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    let change_reason = match previous {
        None => ChangeReason::Initial,
        Some(old) if old.source_binding != source_binding => ChangeReason::ConnectionOrModel,
        Some(old) if old.options_binding != options_binding => ChangeReason::RequestOptions,
        Some(_) if common_prefix_blocks == 0 => ChangeReason::ToolDefinitions,
        Some(_) if common_prefix_blocks == 1 => ChangeReason::StaticInstructions,
        Some(old)
            if old
                .anchor
                .is_some_and(|anchor| common_prefix_blocks <= anchor) =>
        {
            ChangeReason::HistoryProjection
        }
        Some(old) if old.anchor.is_none() && common_prefix_blocks < old.blocks.len() => {
            ChangeReason::UnknownProjectionChange
        }
        Some(_) => ChangeReason::RuntimeOrAppend,
    };
    Some(WireObservation {
        binding,
        source_binding,
        options_binding,
        tools_binding,
        tools_changed,
        change_reason,
        blocks,
        anchor,
        common_prefix_blocks,
        response_digest: None,
    })
}

pub fn record_response(
    observation: &mut Option<WireObservation>,
    turn: &crate::chat::ModelTurn,
    key: &[u8],
) {
    if let Some(observation) = observation {
        observation.response_digest = mac_json(key, turn);
    }
}

pub(crate) fn is_validated_inline_image_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("image_url") => block
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .is_some_and(|url| crate::image_input::validate_image_data_url(url).is_ok()),
        Some("input_image") => block["image_url"]
            .as_str()
            .is_some_and(|url| crate::image_input::validate_image_data_url(url).is_ok()),
        Some("image")
            if block.pointer("/source/type").and_then(Value::as_str) == Some("base64") =>
        {
            let Some(media_type) = block.pointer("/source/media_type").and_then(Value::as_str)
            else {
                return false;
            };
            let Some(data) = block.pointer("/source/data").and_then(Value::as_str) else {
                return false;
            };
            let url = format!("data:{media_type};base64,{data}");
            crate::image_input::validate_image_data_url(&url).is_ok()
        }
        _ => false,
    }
}

fn responses_image_bytes(body: &Value) -> usize {
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| match item["type"].as_str() {
            Some("function_call_output") => item["output"].as_array(),
            Some("message") | None => item["content"].as_array(),
            _ => None,
        })
        .flatten()
        .filter(|block| block["type"] == "input_image")
        .filter_map(|block| block["image_url"].as_str())
        .filter(|url| crate::image_input::validate_image_data_url(url).is_ok())
        .map(str::len)
        .sum()
}

fn inline_image_bytes(block: &Value) -> usize {
    match block["type"].as_str() {
        Some("image_url") => block
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .filter(|url| crate::image_input::validate_image_data_url(url).is_ok())
            .map_or(0, str::len),
        Some("image")
            if block.pointer("/source/type").and_then(Value::as_str) == Some("base64") =>
        {
            let Some(media_type) = block.pointer("/source/media_type").and_then(Value::as_str)
            else {
                return 0;
            };
            let Some(data) = block.pointer("/source/data").and_then(Value::as_str) else {
                return 0;
            };
            let url = format!("data:{media_type};base64,{data}");
            if crate::image_input::validate_image_data_url(&url).is_ok() {
                data.len()
            } else {
                0
            }
        }
        Some("tool_result") => block["content"]
            .as_array()
            .map_or(0, |blocks| blocks.iter().map(inline_image_bytes).sum()),
        _ => 0,
    }
}

/// Compute wire context bytes from an already serialized body buffer so callers
/// avoid re-encoding the request JSON.
pub fn wire_context_bytes_with_len(body: &Value, encoded_len: usize) -> usize {
    let image_bytes = body["messages"].as_array().map_or_else(
        || responses_image_bytes(body),
        |messages| {
            messages
                .iter()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .map(inline_image_bytes)
                .sum::<usize>()
        },
    );
    encoded_len.checked_sub(image_bytes).unwrap_or(usize::MAX)
}

/// Validate encoded text, replay and framing after role/schema/cache projection.
/// Inline image payloads use the independently enforced image budget. Image-like
/// strings in text, tool arguments and schemas remain charged as text. Cached
/// input occupies the same context budget as uncached input.
pub fn wire_context_bytes(body: &Value) -> usize {
    serde_json::to_vec(body).ok().map_or(usize::MAX, |bytes| {
        wire_context_bytes_with_len(body, bytes.len())
    })
}

pub fn validate_wire_budget(
    body: &Value,
    maximum: usize,
) -> Result<(), crate::model_profile::ProfileError> {
    let actual = wire_context_bytes(body);
    if actual > maximum {
        return Err(crate::model_profile::ProfileError::InvalidRequestOption(
            format!("encoded model request exceeds wire byte budget ({actual} > {maximum})"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod wire_budget_tests {
    use super::*;
    use base64::Engine as _;

    fn image() -> String {
        base64::engine::general_purpose::STANDARD.encode(vec![7; 109_684])
    }

    #[test]
    fn wire_budget_excludes_inline_images_but_keeps_text_and_framing() {
        let data = image();
        let url = format!("data:image/jpeg;base64,{data}");
        let openai = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"x".repeat(136_000)},
            {"type":"image_url","image_url":{"url":url,"detail":"auto"}}
        ]}]});
        let anthropic = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"x".repeat(136_000)},
            {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":data}}
        ]}]});
        for body in [openai, anthropic] {
            assert!(serde_json::to_vec(&body).unwrap().len() > 262_144);
            assert!(validate_wire_budget(&body, 262_144).is_ok());
            assert!(validate_wire_budget(&body, 136_000).is_err());
        }
    }

    #[test]
    fn wire_budget_excludes_anthropic_nested_tool_result_images() {
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"read-screen","content":[
                {"type":"text","text":"screen result"},
                {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":image()}}
            ]}
        ]}]});
        assert!(validate_wire_budget(&body, 4096).is_ok());
    }

    #[test]
    fn wire_budget_never_exempts_image_like_text_or_tool_arguments() {
        let url = format!("data:image/jpeg;base64,{}", image());
        for body in [
            json!({"messages":[{"role":"user","content":url}]}),
            json!({"messages":[{"role":"user","content":[{"type":"text","text":url}]}]}),
            json!({"messages":[{"role":"assistant","tool_calls":[{"function":{"arguments":json!({"type":"image_url","image_url":{"url":url}}).to_string()}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","content":json!({"type":"image_url","image_url":{"url":url}}).to_string()}]}]}),
            json!({"tools":[{"name":"image_tool","input_schema":{"type":"image_url","image_url":{"url":url}}}]}),
        ] {
            assert!(validate_wire_budget(&body, 4096).is_err());
        }
    }

    #[test]
    fn wire_budget_retains_invalid_and_remote_image_payloads() {
        for url in [
            format!("https://example.test/{}", "a".repeat(5000)),
            format!("data:image/svg+xml;base64,{}", image()),
            format!("data:image/jpeg;base64,{}", "!".repeat(5000)),
        ] {
            let body = json!({"messages":[{"role":"user","content":[
                {"type":"image_url","image_url":{"url":url}}
            ]}]});
            assert!(validate_wire_budget(&body, 4096).is_err());
        }
    }

    #[test]
    fn wire_budget_still_charges_cache_metadata_and_escaped_text() {
        let body = json!({"system":[{"type":"text","text":"\"\n\\中文".repeat(500),"cache_control":{"type":"ephemeral"}}]});
        let exact = serde_json::to_vec(&body).unwrap().len();
        assert!(validate_wire_budget(&body, exact).is_ok());
        assert!(validate_wire_budget(&body, exact - 1).is_err());
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    fn source() -> crate::replay::SourceContextKey {
        crate::replay::SourceContextKey::derive(
            crate::model_profile::WireProtocol::AnthropicMessages,
            "gateway",
            "model-id",
            "model",
        )
    }
    #[test]
    fn deferred_declaration_changes_are_separate_from_the_reusable_prefix() {
        let mut first = body(1);
        first["tools"] = json!([{"name":"load"}]);
        let initial = observe(&mut first, None, b"key", &source()).unwrap();
        let mut next = first.clone();
        next["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"extra","defer_loading":true}));
        let changed = observe(&mut next, Some(&initial), b"key", &source()).unwrap();
        assert_eq!(changed.tools_changed, Some(true));
        assert_eq!(changed.common_prefix_blocks, initial.blocks.len());
        let stable = observe(&mut next, Some(&changed), b"key", &source()).unwrap();
        assert_eq!(stable.tools_changed, Some(false));
    }

    #[test]
    fn responses_append_preserves_earlier_items_and_charges_only_actual_images() {
        let url = "data:image/jpeg;base64,QUJD";
        let picture = json!({"type":"input_image","image_url":url});
        let mut request = json!({"instructions":"policy","tools":[{"type":"tool_search","execution":"client"}],
            "input":[{"role":"user","content":[picture]},{"type":"function_call_output","output":[picture]},
                {"type":"function_call","arguments":picture.to_string()}]});
        assert_eq!(
            wire_context_bytes(&request),
            request.to_string().len() - 2 * url.len()
        );
        let first = observe(&mut request, None, b"key", &source()).unwrap();
        request["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"tool_search_output","tools":[{"name":"extra"}]}));
        let next = observe(&mut request, Some(&first), b"key", &source()).unwrap();
        assert_eq!(next.common_prefix_blocks, first.blocks.len());
        assert_eq!(next.change_reason, ChangeReason::RuntimeOrAppend);
        request["instructions"] = json!("changed");
        assert_eq!(
            observe(&mut request, Some(&next), b"key", &source())
                .unwrap()
                .change_reason,
            ChangeReason::StaticInstructions
        );
    }

    fn body(count: usize) -> Value {
        let mut messages = (0..count)
            .map(|i| json!({"role":"user","content":[{"type":"text","text":format!("fact {i}")}]}))
            .collect::<Vec<_>>();
        messages.last_mut().unwrap()["content"][0]["cache_control"] = json!({"type":"ephemeral"});
        json!({"model":"test","system":[{"type":"text","text":"rules","cache_control":{"type":"ephemeral"}}],"messages":messages})
    }

    #[test]
    fn moving_an_explicit_history_hint_preserves_plain_text_and_restores_distant_anchors() {
        use crate::chat::{ChatMessage, ChatRole};
        let render = |count: usize| {
            let mut history = (0..count)
                .map(|i| ChatMessage::text(format!("id-{i}"), ChatRole::User, format!("fact {i}")))
                .collect::<Vec<_>>();
            history.push(ChatMessage::system_event(
                crate::runtime_context::MESSAGE_ID,
                "runtime",
            ));
            let messages = history
                .iter()
                .map(|m| json!({"role":"user","content":m.text}))
                .collect::<Vec<_>>();
            let mut body = json!({"messages":messages});
            let request = ModelRequest::text_only(history, crate::prompt::ResponseFormatSpec::None);
            apply_anthropic(
                &mut body,
                &request,
                &json!({"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}}),
            );
            body
        };
        let mut first = render(2);
        let previous = observe(&mut first, None, b"key", &source()).unwrap();
        let old_anchor = previous.anchor.unwrap();
        for distance in [1, 20, 21] {
            let mut next = render(2 + distance);
            assert_eq!(next["messages"][1]["content"], "fact 1");
            let current = observe(&mut next, Some(&previous), b"key", &source()).unwrap();
            assert_eq!(current.common_prefix_blocks, old_anchor + 1);
            assert_eq!(current.change_reason, ChangeReason::RuntimeOrAppend);
            assert_eq!(current.anchor, Some(old_anchor + distance));
            if distance > 20 {
                assert_eq!(next["messages"][1], first["messages"][1]);
            } else {
                assert_eq!(next["messages"][1]["content"], "fact 1");
            }
            assert_eq!(next["messages"][2 + distance]["content"], "runtime");
        }
        let mut changed = render(24);
        changed["messages"][1]["content"] = json!("changed");
        let current = observe(&mut changed, Some(&previous), b"key", &source()).unwrap();
        assert_eq!(current.change_reason, ChangeReason::HistoryProjection);
        assert_eq!(changed["messages"][1]["content"], "changed");
    }

    #[test]
    fn changed_prefix_and_rotated_key_never_restore_an_old_anchor() {
        let first = observe(&mut body(2), None, b"secret", &source()).unwrap();
        let mut unchanged = body(25);
        let next = observe(&mut unchanged, Some(&first), b"secret", &source()).unwrap();
        assert_eq!(next.common_prefix_blocks, first.blocks.len());
        assert!(
            unchanged["messages"][1]["content"][0]
                .get("cache_control")
                .is_some()
        );
        let mut changed = body(25);
        changed["messages"][0]["content"][0]["text"] = "attachment replaced".into();
        let next = observe(&mut changed, Some(&first), b"secret", &source()).unwrap();
        assert_eq!(next.common_prefix_blocks, 2);
        assert_eq!(next.change_reason, ChangeReason::HistoryProjection);
        let mut unanchored = first.clone();
        unanchored.anchor = None;
        let unknown = observe(&mut changed, Some(&unanchored), b"secret", &source()).unwrap();
        assert_eq!(unknown.change_reason, ChangeReason::UnknownProjectionChange);
        assert!(
            changed["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
        let next = observe(&mut body(25), Some(&first), b"new secret", &source()).unwrap();
        assert_eq!(next.common_prefix_blocks, 0);
        assert!(!serde_json::to_string(&first).unwrap().contains("fact"));
    }
    #[test]
    fn configuration_reset_preserves_thinking_and_metadata_corruption_is_disposable() {
        let mut options = json!({"thinking":{"type":"adaptive"},"prompt_cache":{"mode":"anthropic_explicit","cache_history":true}});
        assert!(reset_history(&mut options));
        assert_eq!(
            without_cache(&options),
            json!({"thinking":{"type":"adaptive"}})
        );
        assert_eq!(options["prompt_cache"]["cache_history"], false);
        assert!(!reset_history(&mut options));
        #[derive(Deserialize)]
        struct Stored {
            #[serde(deserialize_with = "deserialize_observation")]
            cache: Option<WireObservation>,
        }
        assert!(
            serde_json::from_value::<Stored>(json!({"cache":{"bad":"metadata"}}))
                .unwrap()
                .cache
                .is_none()
        );
    }

    #[test]
    fn consecutive_parallel_tool_results_use_one_lookback_position() {
        let first = observe(&mut body(2), None, b"secret", &source()).unwrap();
        let mut next = body(3);
        next["messages"][2]["content"] = Value::Array((0..30).map(|i| json!({"type":"tool_result","tool_use_id":format!("id{i}"),"content":"result"})).collect());
        next["messages"][2]["content"][29]["cache_control"] = json!({"type":"ephemeral"});
        observe(&mut next, Some(&first), b"secret", &source()).unwrap();
        assert!(
            next["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }
}

pub fn without_cache(options: &Value) -> Value {
    let mut options = options.clone();
    if let Some(object) = options.as_object_mut() {
        object.remove("prompt_cache");
    }
    options
}

/// Changing the target/configuration requires a new explicit history opt-in.
pub fn reset_history(options: &mut Value) -> bool {
    if let Some(history) = options.pointer_mut("/prompt_cache/cache_history") {
        let changed = *history != Value::Bool(false);
        *history = Value::Bool(false);
        changed
    } else {
        false
    }
}

pub fn deserialize_observation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<WireObservation>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<WireObservation>(value)
        .ok()
        .filter(|value| {
            value.blocks.len() <= 8192
                && value.binding.len() == 64
                && value.blocks.iter().all(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                && value.anchor.is_none_or(|index| index < value.blocks.len())
        }))
}

/// A different connection is an unverified gateway, including for static hints.
pub fn reset_connection(options: &mut Value) -> bool {
    options
        .as_object_mut()
        .is_some_and(|object| object.remove("prompt_cache").is_some())
}
