//! Provider-neutral speech wire protocol contracts shared by hosts.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

/// Closed wire protocol identifier for ASR/TTS speech endpoints.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpeechWireProtocol {
    DeepseekSpeechV1,
    OpenaiCompatibleV1,
}

impl SpeechWireProtocol {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeepseekSpeechV1 => "deepseek_speech_v1",
            Self::OpenaiCompatibleV1 => "openai_compatible_v1",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_wire_protocol_round_trips_and_rejects_unknown_values() {
        for (protocol, wire) in [
            (SpeechWireProtocol::DeepseekSpeechV1, "deepseek_speech_v1"),
            (
                SpeechWireProtocol::OpenaiCompatibleV1,
                "openai_compatible_v1",
            ),
        ] {
            assert_eq!(protocol.as_str(), wire);
            let encoded = serde_json::to_string(&protocol).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: SpeechWireProtocol = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, protocol);
        }
        assert!(serde_json::from_str::<SpeechWireProtocol>("\"unknown_speech_v1\"").is_err());
    }
}
