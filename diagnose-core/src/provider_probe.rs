//! Shared text/vision provider-validation probe.

use crate::chat::{ChatMessage, ChatRole};
use crate::model_capability::ModelCapabilities;

const VISION_MARKER: &str = "LCXL7F";
const VISION_PROBE_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAASgAAABICAYAAABFhGj3AAAB8ElEQVR42u3dMY7DMAxFQd7/0vINZBcm8CnNA9LblDjbBNlakhRaGYEkQEkSoCQBSpIAJQlQkgQoSfoJqKrafsYP4OX9uj/p85/+/NPvR/f8458fUIACFKAA5QICClCAAhSgAAUoQAEKUIACFKAABShAAQpQgAIUoADlAgIKUIACFGADADl9/v5ANL8/oFxgQDlfQAEKUIACFKAABShAAQpQLrD5AwpQFgRQgAIUoFxgQDlfQAEKUIACFKAsyJr/RU/nc/f8AWUBzB9QgAIUoAAFKEBZEEA5H0ABygKYP6AAZUEA5XwABSgLYP6AAhSgAAUoQAHKggDK/NN/kA5QFgRQ5g8oF8T7mz+gAGVBAGX+gAKUBTF/QAHKggDK/AEFKAsCKPMHlAvi/c0fUICyIIAy3+P3F1CAMn9AAcoBAQpQng9QgAKU+wUoQFkg8wcUoCwIoMwXUIAClPkDClAOCFCA8nyAsiD+cSegAOUCAcr8AQUoCwIo9wtQgAIUoAAFKAcEKEC5/4CyIIACFKBcIECZP6AAZUEA5X4B6tMLjv9BrPDnn/5Fy9vvD6AABShAAQpQgAIUoAAFKEABClCAAhSgAAUoQAEKUIACFKAABShAAQpQgAIUoDKAkiRASRKgJAFKkgAlCVCSBChJApSk8B7YCriL5EqlXgAAAABJRU5ErkJggg==";

/// Return the repository-owned benign PNG used by provider validation.
///
/// Safety probes reuse this fixture so testing image moderation never depends on
/// user content, a network download, or a runtime file.
pub fn benign_probe_image_data_url() -> String {
    format!("data:image/png;base64,{VISION_PROBE_PNG_BASE64}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeExpectation {
    pub message: ChatMessage,
    pub required_marker: Option<&'static str>,
}

impl ProbeExpectation {
    /// A correct-looking prefix from an incomplete turn cannot prove that
    /// the configured provider can complete the probe.
    pub fn verify_turn(&self, turn: &crate::chat::ModelTurn) -> Result<(), String> {
        if turn.stop_reason != crate::chat::StopReason::EndTurn || !turn.tool_calls.is_empty() {
            return Err("provider did not complete the text or image probe".into());
        }
        verify_probe_response(self, &turn.text)
    }

    pub fn validated_capabilities(&self) -> Vec<String> {
        let mut capabilities = vec!["text".to_string()];
        if self.required_marker.is_some() {
            capabilities.push("image_input".to_string());
        }
        capabilities
    }
}

pub fn provider_probe_request(capabilities: ModelCapabilities) -> ProbeExpectation {
    if capabilities.image_input {
        ProbeExpectation {
            message: ChatMessage::text(
                "provider-vision-probe",
                ChatRole::User,
                "Read the exact six ASCII characters shown in the attached image and reply with those characters first. Do not guess from this instruction.",
            )
            .with_image(benign_probe_image_data_url()),
            required_marker: Some(VISION_MARKER),
        }
    } else {
        ProbeExpectation {
            message: ChatMessage::text(
                "provider-text-probe",
                ChatRole::User,
                "Reply with the single word: pong",
            ),
            required_marker: None,
        }
    }
}

pub fn verify_probe_response(expectation: &ProbeExpectation, content: &str) -> Result<(), String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("provider returned an empty probe response".to_string());
    }
    match expectation.required_marker {
        Some(marker) if !content.to_ascii_uppercase().starts_with(marker) => {
            Err("provider response did not prove image access".to_string())
        }
        None if !content.eq_ignore_ascii_case("pong") => {
            Err("provider response did not match the fixed text probe token".to_string())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_never_accepts_a_truncated_answer_even_if_the_marker_matches() {
        for image_input in [false, true] {
            let probe = provider_probe_request(ModelCapabilities { image_input });
            let mut turn = crate::chat::ModelTurn {
                text: probe.required_marker.unwrap_or("pong").into(),
                stop_reason: crate::chat::StopReason::MaxTokens,
                ..Default::default()
            };
            assert!(probe.verify_turn(&turn).is_err());
            turn.stop_reason = crate::chat::StopReason::EndTurn;
            assert!(probe.verify_turn(&turn).is_ok());
        }
    }

    #[test]
    fn visual_probe_carries_owned_png_and_requires_marker() {
        let probe = provider_probe_request(ModelCapabilities { image_input: true });
        assert!(
            probe
                .message
                .image_data_urls
                .first()
                .map(String::as_str)
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(verify_probe_response(&probe, "LCXL7F").is_ok());
        assert!(verify_probe_response(&probe, "I can see an image").is_err());
        assert_eq!(probe.validated_capabilities(), vec!["text", "image_input"]);
    }

    #[test]
    fn text_probe_only_requires_nonempty_response() {
        let probe = provider_probe_request(ModelCapabilities::default());
        assert!(probe.message.image_data_urls.is_empty());
        assert!(verify_probe_response(&probe, " pong ").is_ok());
        assert!(verify_probe_response(&probe, "arbitrary provider prose").is_err());
        assert!(verify_probe_response(&probe, " ").is_err());
        assert_eq!(probe.validated_capabilities(), vec!["text"]);
    }
}
