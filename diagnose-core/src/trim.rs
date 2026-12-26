//! Cost accounting for model history and protocol replay.

use serde::Serialize;

use crate::chat::{ChatMessage, ChatRole, ToolCallRef, frame_context_summary};
use crate::token_estimate::{
    IMAGE_CONTEXT_TOKEN_ESTIMATE, MESSAGE_FRAME_TOKENS, estimate_serialized_tokens,
    estimate_text_tokens, estimate_value_tokens,
};

/// Uncalibrated estimated token cost charged against the budget for one message.
/// Always stores raw uncalibrated tokens so session calibration updates never
/// invalidate incremental `cost_start` caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedMessageCost {
    pub tokens: usize,
    pub replay_tokens: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PreparedContextCost(pub Option<PreparedMessageCost>);
// Request-only estimates do not change durable message/provenance identity.
impl PartialEq for PreparedContextCost {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for PreparedContextCost {}

pub fn model_replay_cost(msg: &ChatMessage) -> usize {
    msg.prepared_context_cost.0.map_or_else(
        || {
            msg.replay_disposition
                .as_ref()
                .map_or(0, crate::replay::ReplayDisposition::model_context_cost)
        },
        |cost| cost.replay_tokens,
    )
}

pub fn model_context_cost(msg: &ChatMessage) -> usize {
    if let Some(cost) = msg.prepared_context_cost.0 {
        return cost.tokens;
    }
    let image_tokens = msg
        .image_data_urls
        .len()
        .saturating_mul(IMAGE_CONTEXT_TOKEN_ESTIMATE);
    if let Some(crate::replay::ReplayDisposition::Present { envelope }) = &msg.replay_disposition
        && envelope.codec == crate::replay::ReplayCodec::OpenAiResponsesItems
        && let Some(items) = envelope.resolve_output_anchors(msg)
    {
        return estimate_serialized_tokens(&items)
            .unwrap_or(0)
            .saturating_add(MESSAGE_FRAME_TOKENS)
            .saturating_add(image_tokens);
    }
    if let Some(crate::replay::ReplayDisposition::Present { envelope }) = &msg.replay_disposition
        && envelope.codec == crate::replay::ReplayCodec::AnthropicContentBlocks
    {
        return estimate_value_tokens(&envelope.payload)
            .saturating_add(MESSAGE_FRAME_TOKENS)
            .saturating_add(image_tokens);
    }
    #[derive(Serialize)]
    struct ModelContextCostView<'a> {
        role: ChatRole,
        text: &'a str,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: &'a Vec<ToolCallRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_call_id: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        background_task_id: &'a Option<String>,
    }

    let framed_summary =
        (msg.role == ChatRole::ContextSummary).then(|| frame_context_summary(&msg.text));
    let model_text = framed_summary.as_deref().unwrap_or(&msg.text);
    let base = estimate_serialized_tokens(&ModelContextCostView {
        role: msg.role,
        text: model_text,
        tool_calls: &msg.tool_calls,
        tool_call_id: &msg.tool_call_id,
        background_task_id: &msg.background_task_id,
    })
    .unwrap_or_else(|| estimate_text_tokens(&msg.text));
    base.saturating_add(MESSAGE_FRAME_TOKENS)
        .saturating_add(image_tokens)
        .saturating_add(
            msg.replay_disposition
                .as_ref()
                .map_or(0, crate::replay::ReplayDisposition::model_context_cost),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatRole, ToolCallRef};

    fn user(id: &str, text: &str) -> ChatMessage {
        ChatMessage::text(id, ChatRole::User, text)
    }
    fn calls(id: &str, call_id: &str) -> ChatMessage {
        ChatMessage::agent_tool_calls(
            id,
            "",
            vec![ToolCallRef {
                id: call_id.into(),
                name: "sysinfo".into(),
                arguments_json: "{}".into(),
            }],
        )
    }
    #[test]
    fn context_cost_ignores_server_id_and_uses_fixed_image_allowance() {
        let base = user("short-id", "same model content");
        let mut metadata_heavy = base
            .clone()
            .with_image(format!("data:image/png;base64,{}", "A".repeat(100_000)));
        metadata_heavy.message_id = "server-only-id".repeat(1000);
        assert_eq!(
            model_context_cost(&base).saturating_add(IMAGE_CONTEXT_TOKEN_ESTIMATE),
            model_context_cost(&metadata_heavy)
        );
    }

    #[test]
    fn context_cost_counts_tool_protocol_payload() {
        let short = calls("a1", "c1");
        let mut long = short.clone();
        long.tool_calls[0].arguments_json = format!("{{\"value\":\"{}\"}}", "x".repeat(1000));
        assert!(model_context_cost(&long) > model_context_cost(&short) + 200);
    }
}
