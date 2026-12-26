//! Token-only reservations and late usage for independent review calls.

use serde::{Deserialize, Serialize};

const APPROVAL_REVIEW_FRAME_BYTE_RESERVE: u64 = 8 * 1_024;

/// Bound the complete reviewer request before dialing a provider.
/// The context-fit gate checks estimated tokens against `model_context_tokens`
/// and wire bytes against `MAX_WIRE_REQUEST_BYTES`; the returned reservation
/// keeps a conservative financial upper bound.
pub fn reviewer_token_reservation(
    request: &crate::seam::ModelRequest,
    model_context_tokens: u64,
    runtime_max_output_tokens: u64,
) -> Option<u64> {
    if runtime_max_output_tokens == 0 || model_context_tokens == 0 {
        return None;
    }
    let projected = crate::ui_model_ids::project_request(request);
    let mut raw_bytes = 0u64;
    let mut estimated_input_tokens = 0u64;
    for message in &projected.messages {
        raw_bytes = raw_bytes.checked_add(u64::try_from(message.text.len()).ok()?)?;
        estimated_input_tokens = estimated_input_tokens.checked_add(
            u64::try_from(
                crate::token_estimate::estimate_text_tokens(&message.text)
                    .saturating_add(crate::token_estimate::MESSAGE_FRAME_TOKENS),
            )
            .ok()?,
        )?;
    }
    if raw_bytes > crate::MAX_WIRE_REQUEST_BYTES as u64
        || estimated_input_tokens > model_context_tokens
    {
        return None;
    }
    let input_upper = raw_bytes.checked_add(APPROVAL_REVIEW_FRAME_BYTE_RESERVE)?;
    input_upper.checked_add(runtime_max_output_tokens)
}

/// Split the same review reservation across a source goal's token counters.
pub fn reviewer_goal_usage(
    reserved_tokens: u64,
    runtime_max_output_tokens: u64,
    active_time_ms: u64,
) -> Option<crate::goal::GoalUsage> {
    if runtime_max_output_tokens == 0 {
        return None;
    }
    Some(crate::goal::GoalUsage {
        input_tokens: reserved_tokens.checked_sub(runtime_max_output_tokens)?,
        output_tokens: runtime_max_output_tokens,
        model_calls: 1,
        active_time_ms,
        ..Default::default()
    })
}

/// One review's contribution to usage counters, independent of billing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTokenUsageSettlement {
    pub schema_version: u16,
    pub provider_started: bool,
    pub usage_known: bool,
    pub tokens: u64,
}

impl ReviewTokenUsageSettlement {
    pub fn from_provider_fact(
        provider_started: bool,
        tokens: Option<u64>,
        reserved_tokens: u64,
    ) -> Option<Self> {
        if reserved_tokens == 0 || (!provider_started && tokens.is_some_and(|tokens| tokens != 0)) {
            return None;
        }
        let value = Self {
            schema_version: 1,
            provider_started,
            usage_known: !provider_started || tokens.is_some(),
            tokens: if provider_started {
                tokens.unwrap_or(reserved_tokens)
            } else {
                0
            },
        };
        value.validate(reserved_tokens)
    }

    pub fn state(self) -> &'static str {
        if !self.provider_started {
            "unstarted"
        } else if self.usage_known {
            "known"
        } else {
            "unknown"
        }
    }

    pub fn validate(self, reserved_tokens: u64) -> Option<Self> {
        if self.schema_version != 1
            || reserved_tokens == 0
            || (!self.provider_started && (!self.usage_known || self.tokens != 0))
            || (self.provider_started && !self.usage_known && self.tokens != reserved_tokens)
        {
            return None;
        }
        Some(self)
    }
}

/// Display totals only; settlement always uses each physical provider receipt.
pub fn sum_review_usage(
    a: crate::chat::TokenUsage,
    b: crate::chat::TokenUsage,
) -> crate::chat::TokenUsage {
    fn sum(a: Option<i64>, b: Option<i64>) -> Option<i64> {
        a.zip(b).and_then(|(a, b)| a.checked_add(b))
    }
    crate::chat::TokenUsage {
        input_tokens: sum(a.input_tokens, b.input_tokens),
        output_tokens: sum(a.output_tokens, b.output_tokens),
        cache_read_tokens: sum(a.cache_read_tokens, b.cache_read_tokens),
        cache_write_tokens: sum(a.cache_write_tokens, b.cache_write_tokens),
    }
}

/// A reviewer-shaped request around `prompt` for reservation tests.
#[cfg(test)]
pub(crate) fn review_request(prompt: &str) -> crate::seam::ModelRequest {
    let mut request = crate::seam::ModelRequest::text_only(
        vec![
            crate::chat::ChatMessage::public_system(
                "review-system",
                crate::approval_review::APPROVAL_REVIEW_SYSTEM_PROMPT.to_owned(),
            ),
            crate::chat::ChatMessage::text("review-user", crate::chat::ChatRole::User, prompt),
        ],
        crate::prompt::ResponseFormatSpec::JsonObject,
    );
    request.use_case = crate::model_profile::ModelUseCase::Approval;
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_bound_the_context_without_prices() {
        let reserved =
            reviewer_token_reservation(&review_request("review"), 32768, 128_000).unwrap();
        assert!(reserved > 128_000);
        assert!(reviewer_token_reservation(&review_request("review"), 100, 128_000).is_none());
    }

    #[test]
    fn reservations_measure_the_prompt_after_credential_placeholders() {
        let prompt = "password=x\n".repeat(100);
        let none = crate::redaction::CustomRules::none();
        let redacted = crate::redaction::redact_model_text(&prompt, &none);
        assert!(redacted.len() > prompt.len());
        let request = review_request(&prompt);
        let system = request.messages[0].text.len() as u64;
        let fixed = system + APPROVAL_REVIEW_FRAME_BYTE_RESERVE;
        assert_eq!(
            reviewer_token_reservation(&request, 32768, 2048),
            Some(redacted.len() as u64 + fixed + 2048)
        );
        // Small token window (8192) still succeeds because the byte frame reserve
        // is decoupled from the token context-fit gate.
        assert!(reviewer_token_reservation(&request, 8192, 2048).is_some());
        // A prompt whose redacted token estimate exceeds the configured token window fails.
        let raw_tokens = crate::token_estimate::estimate_text_tokens(&prompt) as u64;
        assert!(reviewer_token_reservation(&request, raw_tokens, 2048).is_none());
    }

    #[test]
    fn reservations_use_the_request_rule_snapshot() {
        use crate::redaction::{CustomMatcher, CustomRule, CustomRules};
        // Short field values replaced by a long placeholder, nested in an
        // encoded JSON string, grow the text the provider receives.
        let rules = CustomRules::compile(
            1,
            &[CustomRule {
                kind: "acme_corporate_credential_value".into(),
                matcher: CustomMatcher::Field("x-acme-key".into()),
            }],
        )
        .unwrap();
        let inner = serde_json::json!({"x-acme-key": "12345678"}).to_string();
        let prompt = serde_json::json!({ "action_json": inner })
            .to_string()
            .repeat(50);
        let mut request = review_request(&prompt);
        let builtin = reviewer_token_reservation(&request, 1 << 20, 2048).unwrap();
        request.custom_redaction = std::sync::Arc::new(rules);
        let projected = crate::ui_model_ids::project_request(&request);
        assert!(
            projected.messages[1]
                .text
                .contains("<redacted:acme_corporate_credential_value>")
        );
        let reserved = reviewer_token_reservation(&request, 1 << 20, 2048).unwrap();
        let sent: u64 = projected.messages.iter().map(|m| m.text.len() as u64).sum();
        assert!(reserved >= sent + 2048);
        assert!(reserved > builtin);
    }

    #[test]
    fn reservations_use_the_request_secret_snapshot() {
        // Eight-byte secret values grow into longer placeholders.
        let prompt = "value=12345678 ".repeat(200);
        let mut request = review_request(&prompt);
        let unprotected = reviewer_token_reservation(&request, 1 << 20, 2048).unwrap();
        request.known_secrets = std::sync::Arc::new(crate::redaction::KnownSecrets::new([(
            "abcdefghijklmnop".to_owned(),
            "12345678".to_owned(),
        )]));
        let projected = crate::ui_model_ids::project_request(&request);
        assert!(!projected.messages[1].text.contains("12345678"));
        let reserved = reviewer_token_reservation(&request, 1 << 20, 2048).unwrap();
        let sent: u64 = projected.messages.iter().map(|m| m.text.len() as u64).sum();
        assert!(reserved >= sent + 2048);
        assert!(reserved > unprotected);
    }

    #[test]
    fn reservations_follow_the_runtime_output_budget_and_reject_invalid_bounds() {
        let small = reviewer_token_reservation(&review_request("review"), 32768, 2048).unwrap();
        let large = reviewer_token_reservation(&review_request("review"), 32768, 128_000).unwrap();
        assert_eq!(large - small, 128_000 - 2048);
        assert!(reviewer_token_reservation(&review_request("review"), 32768, 0).is_none());
        assert!(reviewer_token_reservation(&review_request("review"), 32768, u64::MAX).is_none());
    }

    #[test]
    fn goal_usage_keeps_the_configured_input_and_output_reservations() {
        let tokens = reviewer_token_reservation(&review_request("review"), 32768, 128_000).unwrap();
        let usage = reviewer_goal_usage(tokens, 128_000, 240_000).unwrap();
        assert_eq!(usage.output_tokens, 128_000);
        assert_eq!(usage.input_tokens, tokens - 128_000);
        assert_eq!(usage.total_tokens(), Some(tokens));
        assert_eq!(usage.model_calls, 1);
        assert_eq!(usage.active_time_ms, 240_000);
        assert!(reviewer_goal_usage(tokens, 0, 1).is_none());
        assert!(reviewer_goal_usage(127_999, 128_000, 1).is_none());
    }

    #[test]
    fn unknown_usage_is_held_and_unsent_calls_use_no_tokens() {
        let held = ReviewTokenUsageSettlement::from_provider_fact(true, None, 100).unwrap();
        assert_eq!(held.state(), "unknown");
        assert_eq!(held.tokens, 100);
        let unsent = ReviewTokenUsageSettlement::from_provider_fact(false, None, 100).unwrap();
        assert_eq!(unsent.state(), "unstarted");
        assert_eq!(unsent.tokens, 0);
        assert!(ReviewTokenUsageSettlement::from_provider_fact(false, Some(1), 100).is_none());
        assert!(ReviewTokenUsageSettlement::from_provider_fact(true, None, 0).is_none());
        assert!(
            ReviewTokenUsageSettlement { tokens: 99, ..held }
                .validate(100)
                .is_none()
        );
        let actual = ReviewTokenUsageSettlement::from_provider_fact(true, Some(120), 100).unwrap();
        assert_eq!(actual.state(), "known");
        assert_eq!(actual.tokens, 120);
    }
}
