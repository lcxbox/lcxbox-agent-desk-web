//! Pure measurements of the actual outgoing protocol body and its source set.
use crate::seam::ModelRequest;
use crate::token_estimate::estimate_value_tokens;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequestPreparation {
    /// Uncalibrated estimated input tokens derived from the exact wire body
    /// (with validated inline image payloads charged at the fixed allowance).
    pub estimated_input_tokens: usize,
    pub system_prompt_tokens: usize,
    pub tool_definitions_tokens: usize,
    /// Wire context bytes excluding validated inline image payloads.
    pub wire_context_bytes: usize,
    pub total_bytes: usize,
    /// Physical token ceiling for this call (defaults to profile max minus output reserve).
    pub maximum_input_tokens: usize,
    /// Internal HTTP payload byte ceiling (`MAX_WIRE_REQUEST_BYTES`).
    pub max_wire_bytes: usize,
    pub body_sha256: String,
    pub source_message_ids: Vec<String>,
    /// Conservative input-only token upper bound derived from the exact same
    /// serialized wire body during [`Self::measure_and_encode`].
    pub rendered_input_token_upper_bound: Option<u64>,
}

impl ModelRequestPreparation {
    pub fn measure(
        body: &Value,
        request: &ModelRequest,
        maximum_input_tokens: usize,
    ) -> Result<Self, AgentError> {
        let (prepared, _) = Self::measure_and_encode(body, request, maximum_input_tokens)?;
        Ok(prepared)
    }

    pub fn measure_and_encode(
        body: &Value,
        request: &ModelRequest,
        maximum_input_tokens: usize,
    ) -> Result<(Self, Vec<u8>), AgentError> {
        let bytes = serde_json::to_vec(body)
            .map_err(|_| invalid("The model request could not be encoded"))?;
        let rendered_input_token_upper_bound =
            crate::schedule::model_usage::input_token_upper_bound_with_bytes(
                body,
                &bytes,
                request
                    .messages
                    .iter()
                    .flat_map(|message| message.image_data_urls.iter().map(String::as_str)),
            );
        let wire_context_bytes =
            crate::prompt_cache::wire_context_bytes_with_len(body, bytes.len());
        let estimated_input_tokens = estimate_value_tokens(body);
        let system_prompt_tokens = body
            .get("system")
            .filter(|value| !value.is_null())
            .or_else(|| body.get("instructions").filter(|value| !value.is_null()))
            .map_or_else(
                || {
                    body["messages"].as_array().map_or(0, |messages| {
                        messages
                            .iter()
                            .filter(|message| message["role"] == "system")
                            .map(estimate_value_tokens)
                            .sum()
                    })
                },
                estimate_value_tokens,
            );
        let prepared = Self {
            estimated_input_tokens,
            system_prompt_tokens,
            tool_definitions_tokens: tool_definition_tokens(body),
            wire_context_bytes,
            total_bytes: bytes.len(),
            maximum_input_tokens,
            max_wire_bytes: crate::MAX_WIRE_REQUEST_BYTES,
            body_sha256: format!("{:x}", Sha256::digest(&bytes)),
            source_message_ids: request
                .messages
                .iter()
                .map(|message| message.message_id.clone())
                .collect(),
            rendered_input_token_upper_bound,
        };
        Ok((prepared, bytes))
    }

    pub fn require_fit(&self) -> Result<(), AgentError> {
        if self.total_bytes > self.max_wire_bytes {
            return Err(invalid(format!(
                "The prepared model request requires {} bytes, exceeding the {} byte wire safety ceiling. No model request was sent.",
                self.total_bytes, self.max_wire_bytes
            )));
        }
        if self.estimated_input_tokens > self.maximum_input_tokens {
            return Err(invalid(format!(
                "The prepared model request estimates {} tokens, exceeding its {} token input limit. Required pending calls, unread results and authorization recovery cannot be discarded; no model request was sent.",
                self.estimated_input_tokens, self.maximum_input_tokens
            )));
        }
        Ok(())
    }

    pub fn verify_send(
        body: &Value,
        request: &ModelRequest,
        maximum_input_tokens: usize,
    ) -> Result<(), AgentError> {
        Self::verify_send_and_encode(body, request, maximum_input_tokens)?;
        Ok(())
    }

    pub fn verify_send_and_encode(
        body: &Value,
        request: &ModelRequest,
        maximum_input_tokens: usize,
    ) -> Result<(Self, Vec<u8>), AgentError> {
        let (actual, bytes) = Self::measure_and_encode(body, request, maximum_input_tokens)?;
        actual.verify_request(request)?;
        Ok((actual, bytes))
    }

    pub fn verify_request(&self, request: &ModelRequest) -> Result<(), AgentError> {
        self.require_fit()?;
        if request
            .preparation
            .as_deref()
            .is_some_and(|expected| expected != self)
        {
            let mut error = invalid(
                "The prepared model request changed before dispatch. Its sources, profile or protocol projection must be prepared again; no model request was sent.",
            );
            error.error_code = Some(desk_utils::error::DeskErrorCode::PRECONDITION_FAILED.code());
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn tool_definition_tokens(body: &Value) -> usize {
    body.get("tools")
        .into_iter()
        .chain(
            body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["type"] == "tool_search_output")
                .filter_map(|item| item.get("tools")),
        )
        .map(estimate_value_tokens)
        .sum()
}

pub(crate) fn tool_definition_bytes(body: &Value) -> usize {
    body.get("tools")
        .into_iter()
        .chain(
            body["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["type"] == "tool_search_output")
                .filter_map(|item| item.get("tools")),
        )
        .map(|tools| serde_json::to_vec(tools).map_or(0, |bytes| bytes.len()))
        .sum()
}

fn invalid(message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_ITEM_TOO_LARGE.code()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat::{ChatMessage, ChatRole},
        prompt::ResponseFormatSpec,
    };

    #[test]
    fn over_budget_is_measured_before_the_fit_gate_and_never_silently_sent() {
        let request = ModelRequest::text_only(
            vec![ChatMessage::text("source", ChatRole::User, "中\"文")],
            ResponseFormatSpec::None,
        );
        let body = serde_json::json!({"messages":[{"role":"user","content":"中\"文"}],"tools":[{"function":{"name":"f","parameters":{}}}]});
        let actual_bytes = serde_json::to_vec(&body).unwrap().len();
        let est = estimate_value_tokens(&body);
        let prepared = ModelRequestPreparation::measure(&body, &request, est - 1).unwrap();
        assert_eq!(prepared.wire_context_bytes, actual_bytes);
        assert_eq!(prepared.estimated_input_tokens, est);
        assert_eq!(prepared.source_message_ids, ["source"]);
        assert!(prepared.require_fit().is_err());
        assert!(ModelRequestPreparation::verify_send(&body, &request, est - 1).is_err());
        assert!(
            ModelRequestPreparation::measure(&body, &request, est)
                .unwrap()
                .require_fit()
                .is_ok()
        );
    }

    #[test]
    fn prepared_body_and_actual_sources_must_match_even_when_both_fit() {
        let mut request = ModelRequest::text_only(
            vec![ChatMessage::text("source", ChatRole::User, "hello")],
            ResponseFormatSpec::None,
        );
        let body =
            serde_json::json!({"messages":[{"role":"user","content":"hello"}],"max_tokens":65536});
        request.preparation = Some(Box::new(
            ModelRequestPreparation::measure(&body, &request, 4096).unwrap(),
        ));
        ModelRequestPreparation::verify_send(&body, &request, 4096).unwrap();
        let mut changed = body.clone();
        changed["max_tokens"] = 1024.into();
        assert!(ModelRequestPreparation::verify_send(&changed, &request, 4096).is_err());
        request.messages.clear();
        assert!(ModelRequestPreparation::verify_send(&body, &request, 4096).is_err());
    }
}

#[cfg(test)]
mod responses_tests {
    use super::*;
    use crate::{
        model_observability::WireCacheStats, prompt::ResponseFormatSpec,
        schedule::model_usage::text_request_reservation,
    };
    use serde_json::json;

    #[test]
    fn responses_measure_the_same_final_body_for_budget_reservation_and_telemetry() {
        let mut request = ModelRequest::text_only(vec![], ResponseFormatSpec::None);
        request.native_tools = Some(Box::new(crate::native_tools::NativeTools {
            search: true,
            added: 1,
            ..Default::default()
        }));
        let mut body = json!({"instructions":"策略","tools":[{"type":"tool_search","execution":"client"}],"input":[
            {"type":"tool_search_call","arguments":{"query":"files"}},
            {"type":"tool_search_output","tools":[{"type":"function","name":"index"}]},
            {"type":"message","role":"user","content":"continue"}
        ]});
        let size = body.to_string().len();
        let defs_tokens = estimate_value_tokens(&body["tools"])
            + estimate_value_tokens(&body["input"][1]["tools"]);
        let prepared = ModelRequestPreparation::measure(&body, &request, size).unwrap();
        assert_eq!(
            (prepared.wire_context_bytes, prepared.total_bytes),
            (size, size)
        );
        assert_eq!(
            prepared.system_prompt_tokens,
            estimate_value_tokens(&body["instructions"])
        );
        assert_eq!(prepared.tool_definitions_tokens, defs_tokens);
        assert_eq!(
            text_request_reservation(&body, 512),
            Some(size as u64 + 512 + 5 * 1024)
        );
        let stats = WireCacheStats::measure(&body, &request, None);
        request.preparation = Some(Box::new(prepared));
        assert_eq!(WireCacheStats::measure(&body, &request, None), stats);
        let (encoded_prep, encoded_bytes) =
            ModelRequestPreparation::verify_send_and_encode(&body, &request, size).unwrap();
        assert_eq!(encoded_bytes, serde_json::to_vec(&body).unwrap());
        assert_eq!(
            encoded_prep.rendered_input_token_upper_bound,
            Some(size as u64 + 5 * 1024)
        );
        body["input"][2]["content"] = json!("changed!");
        assert!(ModelRequestPreparation::verify_send_and_encode(&body, &request, size).is_err());
    }
}
