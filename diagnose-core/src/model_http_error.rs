//! Classify provider HTTP failures before a long-running goal chooses whether
//! to wait and retry. A rejected request cannot be treated as an outage.

use desk_agent_protocol::{AgentError, AgentErrorKind};

/// Extract only closed, request-owned diagnostic labels from an upstream error.
/// Provider messages and unknown scalar values can contain reflected user input
/// or credentials, so they are never returned.
pub fn safe_provider_error_metadata(body: &[u8]) -> Option<String> {
    let root: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = root
        .get("error")
        .and_then(serde_json::Value::as_object)
        .or_else(|| root.as_object())?;
    if object
        .get("message")
        .and_then(serde_json::Value::as_str)
        .is_some_and(rejects_required_tool_choice_message)
    {
        return Some("category=unsupported param=tool_choice".to_owned());
    }
    if is_context_limit_exceeded_object(object) {
        return Some("category=context_limit_exceeded".to_owned());
    }
    let category_for = |value: &str| match value.to_ascii_lowercase().as_str() {
        "invalid_request" | "invalid_request_error" | "bad_request" => "invalid_request",
        "authentication_error" | "invalid_api_key" | "unauthorized" => "authentication",
        "permission_error" | "permission_denied" => "permission",
        "rate_limit_error" | "rate_limit_exceeded" => "rate_limit",
        "insufficient_quota" => "quota",
        "model_not_found" => "model_not_found",
        _ => "other",
    };
    let type_category = object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(category_for);
    let code_category = object
        .get("code")
        .and_then(serde_json::Value::as_str)
        .map(category_for);
    let category = match (type_category, code_category) {
        (Some(category), _) if category != "other" => Some(category),
        (_, Some(category)) if category != "other" => Some(category),
        (Some(category), _) => Some(category),
        (None, Some(category)) => Some(category),
        (None, None) => None,
    };
    let param = object
        .get("param")
        .and_then(serde_json::Value::as_str)
        .map(|value| match value {
            "response_format"
            | "response_format.type"
            | "response_format.json_schema"
            | "thinking"
            | "thinking.type"
            | "model"
            | "input"
            | "instructions"
            | "text.format"
            | "max_output_tokens"
            | "messages"
            | "max_tokens"
            | "max_completion_tokens" => value,
            _ => "other",
        });
    match (category, param) {
        (Some(category), Some(param)) => Some(format!("category={category} param={param}")),
        (Some(category), None) => Some(format!("category={category}")),
        (None, Some(param)) => Some(format!("param={param}")),
        (None, None) => None,
    }
}

pub(crate) fn rejects_required_tool_choice_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    (message.contains("tool_choice") || message.contains("tool choice"))
        && [
            "unsupported",
            "not supported",
            "invalid",
            "unknown",
            "required",
            "any",
        ]
        .iter()
        .any(|term| message.contains(term))
}

/// Closed-set detector for provider HTTP 400 context-window-exceeded responses.
/// Never reflects upstream message text into diagnostics.
pub fn is_context_limit_exceeded_body(body: &[u8]) -> bool {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let Some(object) = root
        .get("error")
        .and_then(serde_json::Value::as_object)
        .or_else(|| root.as_object())
    else {
        return false;
    };
    is_context_limit_exceeded_object(object)
}

fn is_context_limit_exceeded_object(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    for field in ["code", "type"] {
        if object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|v| {
                matches!(
                    v.to_ascii_lowercase().as_str(),
                    "context_length_exceeded"
                        | "string_above_max_length"
                        | "model_context_window_exceeded"
                        | "prompt_too_long"
                )
            })
        {
            return true;
        }
    }
    object
        .get("message")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|message| {
            let m = message.to_ascii_lowercase();
            [
                "context_length_exceeded",
                "maximum context length",
                "context length exceeded",
                "prompt is too long",
                "input is too long",
                "exceeds the maximum number of tokens",
                "exceeds model's maximum context",
                "too many tokens",
                "token limit exceeded",
            ]
            .iter()
            .any(|pattern| m.contains(pattern))
        })
}

/// Classify a provider HTTP error status and optional body without reflecting
/// raw upstream text. Context-limit 400 responses carry `AI_CONTEXT_LIMIT_EXCEEDED`.
pub fn from_status_and_body(
    status: u16,
    body: Option<&[u8]>,
    message: impl Into<String>,
) -> AgentError {
    let mut error = from_status(status, message);
    if status == 400 && body.is_some_and(is_context_limit_exceeded_body) {
        error.error_code = Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code());
    }
    error
}

pub fn from_status(status: u16, message: impl Into<String>) -> AgentError {
    let retryable =
        status == 408 || status == 425 || status == 429 || (500..=599).contains(&status);
    let kind = if retryable {
        AgentErrorKind::ModelUnavailable
    } else {
        AgentErrorKind::ModelRejected
    };
    AgentError {
        kind,
        message: message.into(),
        retryable,
        safe_for_model: true,
        error_code: None,
    }
}

/// HTTP Retry-After is either decimal seconds or an HTTP date. The caller
/// bounds this absolute hint by the goal deadline; provider body text is never
/// accepted as a scheduling hint.
pub fn retry_after_unix_ms(raw: &str, now_unix_ms: u64) -> Option<u64> {
    let raw = raw.trim();
    if !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return raw
            .parse::<u64>()
            .ok()
            .map(|seconds| now_unix_ms.saturating_add(seconds.saturating_mul(1_000)));
    }
    let deadline = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw)
        .ok()?;
    u64::try_from(desk_utils::datetime::unix_millis(deadline)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflected_input_never_reaches_diagnostics_or_triggers_an_unrelated_correction() {
        for (message, reject) in [
            ("tool_choice unsupported", true),
            ("invalid input", false),
            ("tool choice", false),
        ] {
            let body = serde_json::json!({"error":{"type":"invalid_request_error","param":"tool_choice","message":format!("{message} sk-secret input_image ciphertext")}});
            let safe = safe_provider_error_metadata(body.to_string().as_bytes()).unwrap();
            assert!(
                !safe.contains("secret")
                    && !safe.contains("input_image")
                    && !safe.contains("ciphertext")
            );
            assert_eq!(rejects_required_tool_choice_message(&safe), reject);
        }
        assert_eq!(
            safe_provider_error_metadata(br#"{"error":{"param":"max_output_tokens"}}"#).as_deref(),
            Some("param=max_output_tokens")
        );
        assert!(safe_provider_error_metadata(b"not json sk-secret").is_none());
    }

    #[test]
    fn only_transient_provider_statuses_are_retryable() {
        for status in [408, 425, 429, 500, 502, 503, 504] {
            let error = from_status(status, "provider unavailable");
            assert_eq!(error.kind, AgentErrorKind::ModelUnavailable);
            assert!(error.retryable);
        }
        for status in [400, 404, 413, 422] {
            let error = from_status(status, "invalid request");
            assert_eq!(error.kind, AgentErrorKind::ModelRejected);
            assert!(!error.retryable);
        }
        for status in [401, 403] {
            let error = from_status(status, "authorization rejected");
            assert_eq!(error.kind, AgentErrorKind::ModelRejected);
            assert!(!error.retryable);
        }
    }

    #[test]
    fn retry_after_parses_header_not_provider_text() {
        assert_eq!(retry_after_unix_ms("120", 1_000), Some(121_000));
        assert_eq!(
            retry_after_unix_ms("Wed, 21 Oct 2015 07:28:00 GMT", 0),
            Some(1_445_412_480_000)
        );
        assert_eq!(retry_after_unix_ms("a long error body", 1_000), None);
    }

    #[test]
    fn context_limit_exceeded_is_classified_without_reflecting_secrets() {
        let openai = br#"{"error":{"code":"context_length_exceeded","message":"sk-secret maximum context length"}}"#;
        let anthropic = br#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum sk-secret"}}"#;
        let other = br#"{"error":{"type":"invalid_request_error","message":"invalid temperature sk-secret"}}"#;
        assert!(is_context_limit_exceeded_body(openai));
        assert!(is_context_limit_exceeded_body(anthropic));
        assert!(!is_context_limit_exceeded_body(other));
        assert_eq!(
            safe_provider_error_metadata(openai).as_deref(),
            Some("category=context_limit_exceeded")
        );
        let err = from_status_and_body(400, Some(anthropic), "context limit");
        assert_eq!(
            err.error_code,
            Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code())
        );
        assert!(!err.message.contains("sk-secret"));
        let err_500 = from_status_and_body(500, Some(openai), "server error");
        assert_eq!(err_500.error_code, None);
    }
}
