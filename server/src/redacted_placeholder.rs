//! Placeholders that the model gateway writes in place of recognised secrets.
//!
//! Content bound for a model has its credentials replaced with
//! `<redacted:kind>`. The original value is never sent back, so a command or a
//! file write that carries a placeholder would run or store the placeholder
//! text instead of the secret. The device refuses such commands and writes.

use desk_agent_protocol::{AgentError, AgentErrorKind};

const MARKER: &str = "<redacted:";

/// Whether `text` carries a redacted-secret placeholder.
pub(crate) fn contains(text: &str) -> bool {
    text.contains(MARKER)
}

/// Refuses text that would be written to a device file while it carries a
/// placeholder. The refusal is not retryable: the same text fails again.
pub(crate) fn refuse_write(text: &str) -> Result<(), AgentError> {
    if !contains(text) {
        return Ok(());
    }
    Err(AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: "the text contains a redacted secret placeholder (<redacted:...>); a redacted \
                  value cannot be restored, so nothing was written"
            .into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{contains, refuse_write};

    #[test]
    fn only_the_gateway_marker_counts_as_a_placeholder() {
        assert!(contains(
            "curl -H 'Authorization: Bearer <redacted:bearer>'"
        ));
        assert!(contains("<redacted:api_key>"));
        assert!(!contains("echo <redacted>"));
        assert!(!contains("redacted: api_key"));
        assert!(!contains(""));
    }

    #[test]
    fn a_write_with_a_placeholder_is_refused_without_retry() {
        assert!(refuse_write("password=hunter2").is_ok());
        let error = refuse_write("password=<redacted:password>").unwrap_err();
        assert!(!error.retryable);
        assert!(error.message.contains("nothing was written"));
    }
}
