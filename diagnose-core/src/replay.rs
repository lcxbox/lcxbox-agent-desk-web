//! Opaque provider replay material carried with agent replies.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::chat::StopReason;
use crate::model_profile::WireProtocol;

pub const PROVIDER_REPLAY_SCHEMA_VERSION: u16 = 1;

/// Versioned digest binding opaque replay material to its provider context.
/// Endpoint URLs and credentials are never copied into the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceContextKey(String);

impl SourceContextKey {
    /// Bind replay to an exact configured connection and endpoint without
    /// persisting either value in the conversation. Trimming surrounding
    /// whitespace and trailing slashes treats the two common spelling variants
    /// as the same endpoint; the remaining URL is deliberately case-sensitive
    /// because URL paths can be case-sensitive.
    pub fn derive_for_endpoint(
        protocol: WireProtocol,
        connection_identity: &str,
        endpoint: &str,
        model_identity: &str,
        model_string: &str,
    ) -> Self {
        let endpoint = endpoint.trim().trim_end_matches('/');
        let connection_and_endpoint = format!("{connection_identity}\0{endpoint}");
        Self::derive(
            protocol,
            &connection_and_endpoint,
            model_identity,
            model_string,
        )
    }

    pub fn derive(
        protocol: WireProtocol,
        endpoint_or_connection_identity: &str,
        model_identity: &str,
        model_string: &str,
    ) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"ladm-source-context-v1\0");
        for component in [
            protocol.as_str(),
            endpoint_or_connection_identity,
            model_identity,
            model_string,
        ] {
            digest.update((component.len() as u64).to_be_bytes());
            digest.update(component.as_bytes());
        }
        Self(format!("v1:{:x}", digest.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Codec determining how an adapter validates and reinserts an opaque payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCodec {
    OpenAiReasoningContent,
    AnthropicContentBlocks,
    /// Ordered output anchors plus protected provider reasoning.
    OpenAiResponsesItems,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReplayEnvelope {
    pub schema_version: u16,
    pub codec: ReplayCodec,
    pub source_context_key: SourceContextKey,
    /// Provider material preserved without projecting it into public DTOs,
    /// content-safety input, or logs.
    pub payload: Value,
}

impl std::fmt::Debug for ProviderReplayEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderReplayEnvelope")
            .field("schema_version", &self.schema_version)
            .field("codec", &self.codec)
            .field("source_context_key", &self.source_context_key)
            .field("payload_bytes", &self.encoded_cost())
            .field("payload", &"<redacted>")
            .finish()
    }
}

impl ProviderReplayEnvelope {
    pub fn new(codec: ReplayCodec, source_context_key: SourceContextKey, payload: Value) -> Self {
        Self {
            schema_version: PROVIDER_REPLAY_SCHEMA_VERSION,
            codec,
            source_context_key,
            payload,
        }
    }

    pub fn validate(&self) -> Result<(), ReplayError> {
        if self.schema_version != PROVIDER_REPLAY_SCHEMA_VERSION {
            return Err(ReplayError::UnsupportedSchemaVersion(self.schema_version));
        }
        match self.codec {
            ReplayCodec::OpenAiResponsesItems
                if !self.payload["items"].is_array()
                    || !self.payload["contract"].is_string()
                    || !self.payload["native"].is_boolean() =>
            {
                Err(ReplayError::InvalidPayload(
                    "Responses replay requires ordered anchors and a projection contract",
                ))
            }
            ReplayCodec::OpenAiReasoningContent if !self.payload.is_string() => Err(
                ReplayError::InvalidPayload("OpenAI reasoning_content replay must be a string"),
            ),
            ReplayCodec::AnthropicContentBlocks if !self.payload.is_array() => Err(
                ReplayError::InvalidPayload("Anthropic replay must be a content-block array"),
            ),
            _ => Ok(()),
        }
    }

    /// Resolve the ordered anchors against the current projected message.
    /// Only this copy supplies text and arguments, including any redactions.
    /// The opaque record therefore never stores a second visible transcript.
    pub fn resolve_output_anchors(&self, message: &crate::chat::ChatMessage) -> Option<Vec<Value>> {
        let mut items = self.payload["items"].as_array()?.clone();
        let mut calls = message.tool_calls.iter();
        let mut remaining = message.text.as_str();
        let mut slots = items
            .iter()
            .filter_map(|item| {
                if item["type"] == "message" {
                    item["content"].as_array()
                } else {
                    None
                }
            })
            .map(Vec::len)
            .sum::<usize>();
        for item in &mut items {
            match item["type"].as_str()? {
                "message" => {
                    for part in item["content"].as_array_mut()? {
                        slots -= 1;
                        let len = if slots == 0 {
                            remaining.len()
                        } else {
                            usize::try_from(part["bytes"].as_u64()?).ok()?
                        };
                        let (text, tail) = remaining.split_at_checked(len)?;
                        remaining = tail;
                        *part =
                            serde_json::json!({"type":"output_text","text":text,"annotations":[]});
                    }
                }
                "function_call" | "tool_search_call" => {
                    let call = calls.next().filter(|call| item["call_id"] == call.id)?;
                    item.as_object_mut()?.remove("original_call_id");
                    if item["type"] == "function_call" {
                        item["name"] = call.name.clone().into();
                        item["arguments"] = call.arguments_json.clone().into();
                    } else {
                        item["arguments"] = serde_json::from_str(&call.arguments_json).ok()?;
                    }
                }
                "reasoning" => {}
                _ => return None,
            }
        }
        (remaining.is_empty() && calls.next().is_none()).then_some(items)
    }

    pub fn encoded_cost(&self) -> usize {
        serde_json::to_vec(self).map_or(0, |bytes| bytes.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayUnavailableReason {
    LegacyUnknown,
    EvictedByStorageLimit,
    InvalidPayload,
    UnsupportedCodec,
}

/// Replay decision frozen when an agent response is parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayDisposition {
    NotRequired {
        source_context_key: SourceContextKey,
    },
    Present {
        envelope: ProviderReplayEnvelope,
    },
    Unavailable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_context_key: Option<SourceContextKey>,
        reason: ReplayUnavailableReason,
    },
}

impl ReplayDisposition {
    pub fn legacy_unknown() -> Self {
        Self::Unavailable {
            source_context_key: None,
            reason: ReplayUnavailableReason::LegacyUnknown,
        }
    }

    pub fn source_context_key(&self) -> Option<&SourceContextKey> {
        match self {
            Self::NotRequired { source_context_key } => Some(source_context_key),
            Self::Present { envelope } => Some(&envelope.source_context_key),
            Self::Unavailable {
                source_context_key, ..
            } => source_context_key.as_ref(),
        }
    }

    pub fn model_context_cost(&self) -> usize {
        match self {
            Self::Present { envelope } => {
                crate::token_estimate::estimate_value_tokens(&envelope.payload)
            }
            _ => 0,
        }
    }
}

/// Provider metadata normalized by stream scanners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResponseMeta {
    /// Server-observed list results for this attempt only. Never persisted.
    #[serde(skip)]
    pub seen_tasks: Vec<crate::subagent::seen::SeenTask>,
    pub context_observation: Option<crate::thinking_context::ProviderContextObservation>,
    pub thinking_prefix: Option<crate::thinking_context::ThinkingPrefixObservation>,
    #[serde(skip)]
    pub cache_projection: Option<crate::prompt_cache::WireObservation>,
    /// Readable provider reasoning for reviewed owner presentation only.
    /// This is never a substitute for opaque protocol replay material.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_reasoning: Option<String>,
    #[serde(default)]
    pub reasoning_observed: bool,
    /// Set by streaming scanners when provider reasoning blocks conflict with
    /// the canonical display projection. Never persisted.
    #[serde(skip)]
    pub reasoning_projection_conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplayDisposition>,
    /// Server-only lineage for the normalized model output. Provider scanners
    /// leave this empty; an information-flow-enforcing seam fills it only after
    /// the request passed the model sink gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    /// Original arguments and notices for tool calls the host normalized, keyed
    /// by call ID. Outside the output envelope; the loop copies them onto the
    /// message.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub normalized_inputs:
        std::collections::BTreeMap<String, crate::model_input::lenient::NormalizedInput>,
}

impl Default for ProviderResponseMeta {
    fn default() -> Self {
        Self {
            seen_tasks: Vec::new(),
            normalized_inputs: Default::default(),
            context_observation: None,
            thinking_prefix: None,
            cache_projection: None,
            display_reasoning: None,
            reasoning_observed: false,
            reasoning_projection_conflict: false,
            reasoning_tokens: None,
            stop_reason: StopReason::Other,
            replay: None,
            data_envelope: None,
        }
    }
}

impl ProviderResponseMeta {
    pub fn without_reasoning(stop_reason: StopReason) -> Self {
        Self {
            stop_reason,
            ..Self::default()
        }
    }

    pub fn validate_for_tool_calls(&self, has_tool_calls: bool) -> Result<(), ReplayError> {
        if has_tool_calls && self.replay.is_none() {
            return Err(ReplayError::MissingOrUnexpectedDisposition);
        }
        if let Some(ReplayDisposition::Present { envelope }) = &self.replay {
            envelope.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    UnsupportedSchemaVersion(u16),
    UnsupportedCodec(ReplayCodec),
    InvalidPayload(&'static str),
    MissingOrUnexpectedDisposition,
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(version) => {
                write!(f, "unsupported provider replay schema version: {version}")
            }
            Self::UnsupportedCodec(codec) => write!(f, "unsupported replay codec: {codec:?}"),
            Self::InvalidPayload(detail) => write!(f, "invalid replay payload: {detail}"),
            Self::MissingOrUnexpectedDisposition => {
                f.write_str("agent tool-call responses require a replay disposition")
            }
        }
    }
}

impl std::error::Error for ReplayError {}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn source() -> SourceContextKey {
        SourceContextKey::derive(
            WireProtocol::OpenAiChatCompletions,
            "connection:7",
            "model:9",
            "custom-model",
        )
    }

    #[test]
    fn source_key_is_deterministic_and_secret_free() {
        let first = source();
        let second = source();
        assert_eq!(first, second);
        assert!(first.as_str().starts_with("v1:"));
        assert!(!first.as_str().contains("custom-model"));
    }

    #[test]
    fn envelope_debug_never_exposes_opaque_reasoning() {
        let secret_reasoning = "private chain of thought sentinel";
        let envelope = ProviderReplayEnvelope::new(
            ReplayCodec::OpenAiReasoningContent,
            source(),
            Value::String(secret_reasoning.to_string()),
        );

        let debug = format!("{envelope:?}");
        assert!(!debug.contains(secret_reasoning));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("payload_bytes"));
    }

    #[test]
    fn endpoint_source_key_is_exact_and_connection_scoped() {
        let key = |connection: &str, endpoint: &str, protocol, model: &str| {
            SourceContextKey::derive_for_endpoint(protocol, connection, endpoint, "model:9", model)
        };
        let base = key(
            "connection:7",
            "https://gateway.test/CasePath/",
            WireProtocol::OpenAiChatCompletions,
            "custom-model",
        );
        assert_eq!(
            base,
            key(
                "connection:7",
                " https://gateway.test/CasePath ",
                WireProtocol::OpenAiChatCompletions,
                "custom-model",
            )
        );
        assert_ne!(
            base,
            key(
                "connection:7",
                "https://gateway.test/casepath",
                WireProtocol::OpenAiChatCompletions,
                "custom-model",
            ),
            "case-sensitive endpoint paths must not share opaque replay",
        );
        assert_ne!(
            base,
            key(
                "connection:8",
                "https://gateway.test/CasePath",
                WireProtocol::OpenAiChatCompletions,
                "custom-model",
            )
        );
        assert_ne!(
            base,
            key(
                "connection:7",
                "https://gateway.test/CasePath",
                WireProtocol::AnthropicMessages,
                "custom-model",
            )
        );
        assert_ne!(
            base,
            key(
                "connection:7",
                "https://gateway.test/CasePath",
                WireProtocol::OpenAiChatCompletions,
                "renamed-model",
            )
        );
        assert!(!base.as_str().contains("gateway.test"));
    }

    #[test]
    fn validates_codec_payload_shape() {
        ProviderReplayEnvelope::new(
            ReplayCodec::OpenAiReasoningContent,
            source(),
            json!("opaque reasoning"),
        )
        .validate()
        .unwrap();
        assert!(
            ProviderReplayEnvelope::new(
                ReplayCodec::AnthropicContentBlocks,
                source(),
                json!({"not": "blocks"}),
            )
            .validate()
            .is_err()
        );
    }

    #[test]
    fn tool_call_metadata_requires_a_disposition() {
        let meta = ProviderResponseMeta::without_reasoning(StopReason::ToolUse);
        assert!(meta.validate_for_tool_calls(true).is_err());
        assert!(meta.validate_for_tool_calls(false).is_ok());
        let meta = ProviderResponseMeta {
            replay: Some(ReplayDisposition::Present {
                envelope: ProviderReplayEnvelope::new(
                    ReplayCodec::OpenAiReasoningContent,
                    source(),
                    json!("full reasoning"),
                ),
            }),
            ..meta
        };
        assert!(meta.validate_for_tool_calls(false).is_ok());
        assert!(meta.validate_for_tool_calls(true).is_ok());
        let mut invalid = meta;
        if let Some(ReplayDisposition::Present { envelope }) = &mut invalid.replay {
            envelope.payload = json!({"wrong":"shape"});
        }
        assert!(invalid.validate_for_tool_calls(false).is_err());
    }
}
