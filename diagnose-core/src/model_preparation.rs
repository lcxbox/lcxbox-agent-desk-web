//! Pure measurements of the actual outgoing protocol body and its source set.
use crate::seam::ModelRequest;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequestPreparation {
    pub context_bytes: usize,
    pub total_bytes: usize,
    pub maximum_context_bytes: usize,
    pub system_prompt_bytes: usize,
    pub tool_definitions_bytes: usize,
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
        maximum_context_bytes: usize,
    ) -> Result<Self, AgentError> {
        let (prepared, _) = Self::measure_and_encode(body, request, maximum_context_bytes)?;
        Ok(prepared)
    }

    pub fn measure_and_encode(
        body: &Value,
        request: &ModelRequest,
        maximum_context_bytes: usize,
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
        let prepared = Self {
            context_bytes: crate::prompt_cache::wire_context_bytes(body),
            total_bytes: bytes.len(),
            maximum_context_bytes,
            system_prompt_bytes: body
                .get("system")
                .or_else(|| body.get("instructions"))
                .map_or_else(
                    || {
                        body["messages"].as_array().map_or(0, |messages| {
                            messages
                                .iter()
                                .filter(|message| message["role"] == "system")
                                .map(|message| {
                                    serde_json::to_vec(message).map_or(0, |bytes| bytes.len())
                                })
                                .sum()
                        })
                    },
                    |system| serde_json::to_vec(system).map_or(0, |bytes| bytes.len()),
                ),
            tool_definitions_bytes: tool_definition_bytes(body),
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
        if self.context_bytes > self.maximum_context_bytes {
            return Err(invalid(format!(
                "The prepared model request requires {} bytes, exceeding its {} byte context budget. Required pending calls, unread results and authorization recovery cannot be discarded; no model request was sent.",
                self.context_bytes, self.maximum_context_bytes
            )));
        }
        Ok(())
    }

    pub fn verify_send(
        body: &Value,
        request: &ModelRequest,
        maximum: usize,
    ) -> Result<(), AgentError> {
        Self::verify_send_and_encode(body, request, maximum)?;
        Ok(())
    }

    pub fn verify_send_and_encode(
        body: &Value,
        request: &ModelRequest,
        maximum: usize,
    ) -> Result<(Self, Vec<u8>), AgentError> {
        let (actual, bytes) = Self::measure_and_encode(body, request, maximum)?;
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
        let actual = serde_json::to_vec(&body).unwrap().len();
        let prepared = ModelRequestPreparation::measure(&body, &request, actual - 1).unwrap();
        assert_eq!(prepared.context_bytes, actual);
        assert_eq!(prepared.source_message_ids, ["source"]);
        assert!(prepared.require_fit().is_err());
        assert!(ModelRequestPreparation::verify_send(&body, &request, actual - 1).is_err());
        assert!(
            ModelRequestPreparation::measure(&body, &request, actual)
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
        let defs = body["tools"].to_string().len() + body["input"][1]["tools"].to_string().len();
        let prepared = ModelRequestPreparation::measure(&body, &request, size).unwrap();
        assert_eq!((prepared.context_bytes, prepared.total_bytes), (size, size));
        assert_eq!(
            prepared.system_prompt_bytes,
            body["instructions"].to_string().len()
        );
        assert_eq!(prepared.tool_definitions_bytes, defs);
        assert_eq!(
            text_request_reservation(&body, 512),
            Some(size as u64 + 512 + 5 * 1024)
        );
        let stats = WireCacheStats::measure(&body, &request, None);
        request.preparation = Some(Box::new(prepared));
        assert_eq!(WireCacheStats::measure(&body, &request, None), stats);
        assert_eq!(
            (stats.definition_bytes, stats.request_bytes),
            (defs as u64, size as u64)
        );
        assert_eq!(
            (stats.search_definitions, stats.search_added, stats.deferred),
            (Some(1), Some(1), None)
        );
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
