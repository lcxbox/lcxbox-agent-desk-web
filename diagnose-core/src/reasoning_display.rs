//! Bounded readable reasoning for reviewed UI presentation, independent of replay.
use serde_json::Value;
pub const MAX_BYTES: usize = 32 * 1024;

pub fn bounded(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let mut end = text.len().min(MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(text[..end].to_string())
}

/// Join non-empty reasoning segments with `\n`, matching streaming emission order.
pub fn join_segments<'a>(segments: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut text = String::new();
    for segment in segments {
        if segment.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(segment);
        if text.len() >= MAX_BYTES {
            break;
        }
    }
    bounded(&text)
}

pub fn anthropic_blocks(blocks: &Value) -> Option<String> {
    let blocks = blocks.as_array()?;
    join_segments(blocks.iter().filter_map(|block| {
        if block["type"] != "thinking" {
            return None;
        }
        block["thinking"].as_str()
    }))
}

pub fn review_text(answer: &str, reasoning: Option<&str>) -> String {
    let answer = crate::openui::review(answer);
    match reasoning.and_then(bounded) {
        Some(reasoning) => format!("Model reasoning:\n{reasoning}\n\nAgent answer:\n{answer}"),
        None => answer.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reasoning_display_excludes_signatures_redacted_blocks_and_empty_content() {
        assert_eq!(
            anthropic_blocks(&serde_json::json!([
                {"type":"thinking", "thinking":"visible", "signature":"private-signature"},
                {"type":"redacted_thinking", "data":"private-redacted"},
                {"type":"text", "text":"answer"}
            ]))
            .as_deref(),
            Some("visible")
        );
        assert!(bounded(" \n").is_none());
        assert!(bounded(&"中".repeat(MAX_BYTES)).unwrap().len() <= MAX_BYTES);
        assert!(review_text("answer", Some("visible")).contains("visible"));
        assert_eq!(review_text("answer", None), "answer");
    }
}
