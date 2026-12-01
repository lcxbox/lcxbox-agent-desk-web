//! Descriptions of frame decode failures that never echo frame content.
//!
//! A serde message quotes the offending value ("invalid type: string \"…\"");
//! for frames that carry owner secret values that would put a value into a
//! receipt or a log. Only the error category and position are reported.

use desk_signal_facade::error::DeskSignalFacadeError;

/// The category and position of a JSON decode failure.
pub(crate) fn json_error_summary(error: &serde_json::Error) -> String {
    let category = match error.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    };
    format!(
        "{category} error at line {} column {}",
        error.line(),
        error.column()
    )
}

/// As [`json_error_summary`] for a signaling payload decode; the facade's own
/// errors carry no frame content.
pub(crate) fn payload_error_summary(error: &DeskSignalFacadeError) -> String {
    match error {
        DeskSignalFacadeError::JsonError(error) => json_error_summary(error),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decode_failure_names_its_category_and_position_but_no_value() {
        let error = serde_json::from_str::<std::collections::BTreeMap<String, u32>>(
            "{\"abcdefghijklmnop\": \"sk-private-value\"}",
        )
        .unwrap_err();
        assert!(error.to_string().contains("sk-private-value"));
        let summary = json_error_summary(&error);
        assert_eq!(summary, "data error at line 1 column 39");

        let error = serde_json::from_value::<std::collections::BTreeMap<String, u32>>(
            serde_json::json!({"abcdefghijklmnop": "sk-private-value"}),
        )
        .unwrap_err();
        let summary = payload_error_summary(&DeskSignalFacadeError::JsonError(error));
        assert!(!summary.contains("sk-private-value"), "{summary}");
        assert!(summary.starts_with("data error"), "{summary}");
    }
}
