//! Zero-allocation ASCII/CJK-weighted token estimation and integer calibration.

use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Fixed token estimate charged for each validated inline image block.
pub const IMAGE_CONTEXT_TOKEN_ESTIMATE: usize = 1_500;

/// Per-message framing token allowance added to every serialized chat message.
pub const MESSAGE_FRAME_TOKENS: usize = 4;

/// Default calibration factor (`1.0x`).
pub const DEFAULT_CALIBRATION_PERMILLE: u32 = 1_000;

/// Lower clamp bound for session token calibration (`0.5x`).
pub const MIN_CALIBRATION_PERMILLE: u32 = 500;

/// Upper clamp bound for session token calibration (`2.0x`).
pub const MAX_CALIBRATION_PERMILLE: u32 = 2_000;

/// Minimum estimated input tokens required before anchoring a calibration ratio.
pub const MIN_CALIBRATION_ESTIMATE_TOKENS: u64 = 256;

/// Source of the displayed token count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageSource {
    ProviderAnchored,
    #[default]
    Estimated,
}

/// Pure-integer calibration state persisted with `ContextUsageBasis`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenCalibration {
    #[serde(default = "default_calibration_permille")]
    pub calibration_permille: u32,
    #[serde(default)]
    pub anchored_input_tokens: Option<u64>,
    #[serde(default)]
    pub anchored_estimated_tokens: Option<u64>,
    #[serde(default)]
    pub usage_source: ContextUsageSource,
}

pub const fn default_calibration_permille() -> u32 {
    DEFAULT_CALIBRATION_PERMILLE
}

impl Default for TokenCalibration {
    fn default() -> Self {
        Self {
            calibration_permille: DEFAULT_CALIBRATION_PERMILLE,
            anchored_input_tokens: None,
            anchored_estimated_tokens: None,
            usage_source: ContextUsageSource::Estimated,
        }
    }
}

impl TokenCalibration {
    pub fn clamped_permille(self) -> u32 {
        self.calibration_permille
            .clamp(MIN_CALIBRATION_PERMILLE, MAX_CALIBRATION_PERMILLE)
    }

    pub fn update_from_observation(
        &mut self,
        actual_input_tokens: u64,
        cleared_input_tokens: Option<u64>,
        estimated_input_tokens: u64,
    ) {
        if let Some(permille) = compute_calibration_permille(
            actual_input_tokens,
            cleared_input_tokens,
            estimated_input_tokens,
        ) {
            self.calibration_permille = permille;
        }
        self.anchored_input_tokens = Some(actual_input_tokens);
        self.anchored_estimated_tokens = Some(estimated_input_tokens);
        self.usage_source = ContextUsageSource::ProviderAnchored;
    }

    /// Clear the anchored snapshot after same-model compaction while keeping
    /// the learned tokenizer ratio.
    pub fn clear_anchor(&mut self) {
        self.anchored_input_tokens = None;
        self.anchored_estimated_tokens = None;
        self.usage_source = ContextUsageSource::Estimated;
    }

    /// Reset anchor and calibration ratio after a model, protocol or profile change.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Estimate tokens from raw UTF-8 bytes without allocating:
/// ASCII bytes count at `0.25` tokens/byte (`div_ceil(4)`);
/// non-ASCII bytes count at `0.5` tokens/byte (`div_ceil(2)`).
#[inline]
pub fn estimate_text_tokens(text: &str) -> usize {
    let mut writer = TokenCountWriter::default();
    writer.push_bytes(text.as_bytes());
    writer.finish()
}

/// Streaming zero-allocation token counter over arbitrary UTF-8 byte chunks.
/// Because UTF-8 strictly separates ASCII (`< 0x80`) from multibyte bytes
/// (`>= 0x80`), classification is independent of chunk boundaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCountWriter {
    pub ascii_bytes: usize,
    pub non_ascii_bytes: usize,
}

impl TokenCountWriter {
    #[inline]
    pub fn push_bytes(&mut self, buf: &[u8]) {
        let mut ascii = 0usize;
        let mut non_ascii = 0usize;
        for &b in buf {
            if b < 0x80 {
                ascii += 1;
            } else {
                non_ascii += 1;
            }
        }
        self.ascii_bytes = self.ascii_bytes.saturating_add(ascii);
        self.non_ascii_bytes = self.non_ascii_bytes.saturating_add(non_ascii);
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    #[inline]
    pub const fn finish(self) -> usize {
        self.ascii_bytes
            .div_ceil(4)
            .saturating_add(self.non_ascii_bytes.div_ceil(2))
    }
}

impl Write for TokenCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.push_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Stream-estimate tokens for any `Serialize` value without allocating a JSON buffer.
pub fn estimate_serialized_tokens<T: Serialize + ?Sized>(value: &T) -> Option<usize> {
    let mut writer = TokenCountWriter::default();
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.finish())
}

/// Zero-allocation iterative estimator for a `serde_json::Value`.
///
/// Validated inline image blocks (OpenAI `image_url`, Anthropic base64 `image`,
/// and Responses `input_image`) skip their base64 pixel payload and charge
/// [`IMAGE_CONTEXT_TOKEN_ESTIMATE`] each.
#[inline(never)]
pub fn estimate_value_tokens(value: &Value) -> usize {
    let (writer, image_tokens) = value_token_counts(value);
    writer.finish().saturating_add(image_tokens)
}

/// Returns raw UTF-8 byte counts and inline image token allowance for `value`.
/// Callers computing additive deltas subtract counts before rounding up.
#[inline(never)]
pub(crate) fn value_token_counts(value: &Value) -> (TokenCountWriter, usize) {
    let mut writer = TokenCountWriter::default();
    let mut image_tokens = 0usize;
    let mut stack: Vec<&Value> = vec![value];

    while let Some(val) = stack.pop() {
        match val {
            Value::Null => writer.ascii_bytes = writer.ascii_bytes.saturating_add(4),
            Value::Bool(true) => writer.ascii_bytes = writer.ascii_bytes.saturating_add(4),
            Value::Bool(false) => writer.ascii_bytes = writer.ascii_bytes.saturating_add(5),
            Value::Number(num) => {
                let _ = write!(&mut writer, "{num}");
            }
            Value::String(s) => {
                // JSON string quotes + raw UTF-8 bytes (ignoring rare escape inflation,
                // which calibration absorbs).
                writer.ascii_bytes = writer.ascii_bytes.saturating_add(2);
                writer.push_str(s);
            }
            Value::Array(items) => {
                writer.ascii_bytes = writer.ascii_bytes.saturating_add(2);
                if items.len() > 1 {
                    writer.ascii_bytes = writer.ascii_bytes.saturating_add(items.len() - 1);
                }
                for item in items.iter().rev() {
                    stack.push(item);
                }
            }
            Value::Object(map) => {
                if crate::prompt_cache::is_validated_inline_image_block(val) {
                    image_tokens = image_tokens.saturating_add(IMAGE_CONTEXT_TOKEN_ESTIMATE);
                    continue;
                }
                writer.ascii_bytes = writer.ascii_bytes.saturating_add(2);
                if map.len() > 1 {
                    writer.ascii_bytes = writer.ascii_bytes.saturating_add(map.len() - 1);
                }
                for (key, child) in map.iter().rev() {
                    stack.push(child);
                    // Key framing: `"key":`
                    writer.ascii_bytes = writer.ascii_bytes.saturating_add(3);
                    writer.push_str(key);
                }
            }
        }
    }

    (writer, image_tokens)
}

/// Apply conservative upward-rounded integer calibration (`permille / 1000`).
#[inline]
pub fn apply_calibration(raw: usize, permille: u32) -> usize {
    if raw == 0 {
        return 0;
    }
    let permille = permille.clamp(MIN_CALIBRATION_PERMILLE, MAX_CALIBRATION_PERMILLE);
    let scaled = (raw as u128).saturating_mul(permille as u128);
    usize::try_from(scaled.saturating_add(999) / 1_000).unwrap_or(usize::MAX)
}

/// `u64` variant of [`apply_calibration`].
#[inline]
pub fn apply_calibration_u64(raw: u64, permille: u32) -> u64 {
    if raw == 0 {
        return 0;
    }
    let permille = permille.clamp(MIN_CALIBRATION_PERMILLE, MAX_CALIBRATION_PERMILLE);
    let scaled = (raw as u128).saturating_mul(permille as u128);
    u64::try_from(scaled.saturating_add(999) / 1_000).unwrap_or(u64::MAX)
}

/// Compute a clamped integer calibration ratio (`500..=2_000`) from observed
/// provider input tokens. When Anthropic `clear_thinking_20251015` cleared
/// server-side thinking tokens, add `cleared_input_tokens` back so the ratio
/// reflects the tokenizer behavior of what was sent on the wire.
pub fn compute_calibration_permille(
    actual_input_tokens: u64,
    cleared_input_tokens: Option<u64>,
    estimated_input_tokens: u64,
) -> Option<u32> {
    if estimated_input_tokens < MIN_CALIBRATION_ESTIMATE_TOKENS {
        return None;
    }
    let effective = actual_input_tokens.saturating_add(cleared_input_tokens.unwrap_or(0));
    let ratio = (effective as u128).saturating_mul(1_000) / (estimated_input_tokens as u128);
    let clamped = ratio.clamp(
        MIN_CALIBRATION_PERMILLE as u128,
        MAX_CALIBRATION_PERMILLE as u128,
    ) as u32;
    Some(clamped)
}

/// Minimum output token reserve kept available when deriving the effective input limit.
#[inline]
pub const fn min_output_reserve_tokens(
    max_context_tokens: usize,
    runtime_max_output_tokens: i64,
) -> usize {
    let runtime = if runtime_max_output_tokens <= 0 {
        0
    } else if runtime_max_output_tokens as u128 > usize::MAX as u128 {
        usize::MAX
    } else {
        runtime_max_output_tokens as usize
    };
    let quarter = max_context_tokens / 4;
    let cap = 16_384usize;
    let a = if runtime < cap { runtime } else { cap };
    if a < quarter { a } else { quarter }
}

/// Derive the default input token ceiling for a model profile when no platform
/// trigger policy is attached (e.g. probes, approvals, content safety).
#[inline]
pub const fn default_input_token_limit(
    max_context_tokens: usize,
    runtime_max_output_tokens: i64,
) -> usize {
    let reserve = min_output_reserve_tokens(max_context_tokens, runtime_max_output_tokens);
    let limit = max_context_tokens.saturating_sub(reserve);
    if limit == 0 { 1 } else { limit }
}

/// Conservative conversion from a remaining token allowance to UTF-8 bytes
/// (used only at byte-bounded I/O surfaces like attachment paging and memory blocks).
#[inline]
pub const fn tokens_to_conservative_bytes(tokens: usize) -> usize {
    tokens.saturating_mul(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::json;

    #[test]
    fn text_and_streaming_writer_match_across_chunk_boundaries() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
        // 1 CJK char = 3 non-ASCII bytes -> ceil(3/2) = 2 tokens
        assert_eq!(estimate_text_tokens("中"), 2);
        // 2 CJK chars = 6 non-ASCII bytes -> ceil(6/2) = 3 tokens
        assert_eq!(estimate_text_tokens("中文"), 3);

        let sample = "hello 世界! JSON: {\"k\":\"测试内容\"}";
        let expected = estimate_text_tokens(sample);
        let mut writer = TokenCountWriter::default();
        for chunk in sample.as_bytes().chunks(3) {
            writer.write_all(chunk).unwrap();
        }
        assert_eq!(writer.finish(), expected);
    }

    #[test]
    fn value_estimator_charges_inline_images_as_fixed_allowance() {
        let data = base64::engine::general_purpose::STANDARD.encode(vec![7; 109_684]);
        let url = format!("data:image/jpeg;base64,{data}");
        let openai = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"describe"},
            {"type":"image_url","image_url":{"url":url,"detail":"auto"}}
        ]}]});
        let anthropic = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"describe"},
            {"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":data}}
        ]}]});
        let responses = json!({"input":[{"type":"message","role":"user","content":[
            {"type":"input_text","text":"describe"},
            {"type":"input_image","image_url":format!("data:image/jpeg;base64,{data}")}
        ]}]});
        for body in [openai, anthropic, responses] {
            let est = estimate_value_tokens(&body);
            assert!(
                (IMAGE_CONTEXT_TOKEN_ESTIMATE..IMAGE_CONTEXT_TOKEN_ESTIMATE + 200).contains(&est),
                "unexpected image estimate: {est}"
            );
        }
    }

    #[test]
    fn value_estimator_handles_deep_nesting_without_stack_overflow() {
        let mut v = json!("leaf");
        for _ in 0..400 {
            v = json!({"n": v});
        }
        assert!(estimate_value_tokens(&v) > 400);
    }

    #[test]
    fn calibration_rounds_up_clamps_and_accounts_for_cleared_thinking() {
        assert_eq!(apply_calibration(0, 1_500), 0);
        assert_eq!(apply_calibration(1, 1_000), 1);
        assert_eq!(apply_calibration(10, 1_250), 13);
        assert_eq!(apply_calibration(100, 100), 50); // clamped to 500
        assert_eq!(apply_calibration(100, 9_000), 200); // clamped to 2000

        assert_eq!(compute_calibration_permille(200, None, 255), None);
        assert_eq!(compute_calibration_permille(100, None, 1_000), Some(500));
        assert_eq!(
            compute_calibration_permille(5_000, None, 1_000),
            Some(2_000)
        );
        // Anthropic cleared thinking is added back when computing permille.
        assert_eq!(
            compute_calibration_permille(60_000, Some(40_000), 100_000),
            Some(1_000)
        );
    }

    #[test]
    fn default_input_limit_does_not_halve_128k_model_with_64k_output() {
        assert_eq!(default_input_token_limit(128_000, 65_536), 111_616);
        assert_eq!(default_input_token_limit(4_096, 65_536), 3_072);
    }
}
