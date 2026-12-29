//! Shared wire contracts for desktop assistance sessions across Manager, OSS signal,
//! Web, Android, and iOS control ends.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

pub const DEFAULT_MAX_DURATION_SECS: u32 = 120;
pub const DEFAULT_MAX_IMAGES: u32 = 10;
pub const DEFAULT_MIN_IMAGE_INTERVAL_SECS: u32 = 5;
pub const DEFAULT_LEASE_RENEW_SECS: u32 = 12;
pub const DEFAULT_LEASE_TTL_SECS: u32 = 30;
pub const MAX_JPEG_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 4096;
pub const MAX_PROMPT_BYTES: usize = 4096;
pub const MAX_WAV_BYTES: usize = 2 * 1024 * 1024;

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
pub enum DesktopAssistanceMode {
    AskOnce,
    ContinuousObserve,
}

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
pub enum DesktopAssistanceStatus {
    Active,
    Completed,
    Stopped,
    Expired,
    Revoked,
}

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
pub enum DesktopAssistanceTrigger {
    Initial,
    Change,
    FollowUp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DesktopAssistanceCapabilities {
    pub available: bool,
    pub vision_available: bool,
    pub asr_available: bool,
    pub tts_available: bool,
    pub unavailable_reason: Option<String>,
    pub asr_unavailable_reason: Option<String>,
    pub tts_unavailable_reason: Option<String>,
    pub max_duration_secs: u32,
    pub max_images: u32,
    pub min_image_interval_secs: u32,
    pub lease_renew_secs: u32,
    pub lease_ttl_secs: u32,
}

impl Default for DesktopAssistanceCapabilities {
    fn default() -> Self {
        Self {
            available: false,
            vision_available: false,
            asr_available: false,
            tts_available: false,
            unavailable_reason: None,
            asr_unavailable_reason: None,
            tts_unavailable_reason: None,
            max_duration_secs: DEFAULT_MAX_DURATION_SECS,
            max_images: DEFAULT_MAX_IMAGES,
            min_image_interval_secs: DEFAULT_MIN_IMAGE_INTERVAL_SECS,
            lease_renew_secs: DEFAULT_LEASE_RENEW_SECS,
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StartDesktopAssistanceRequest {
    /// Device identifier (`device_id` string for both Manager and OSS signal).
    pub device_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub mode: DesktopAssistanceMode,
    pub prompt: String,
    #[serde(default)]
    pub utterance_id: Option<String>,
    #[serde(default)]
    pub input_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DesktopAssistanceSessionView {
    pub observation_id: String,
    pub device_id: String,
    pub mode: DesktopAssistanceMode,
    pub prompt: String,
    pub input_version: u64,
    pub expires_at_unix_ms: i64,
    pub remaining_images: u32,
    pub status: DesktopAssistanceStatus,
    pub video_source_key: Option<String>,
    pub last_answer_id: Option<String>,
    pub last_answer_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RenewDesktopAssistanceRequest {
    pub observation_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StopDesktopAssistanceRequest {
    pub observation_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StopDesktopAssistanceResponse {
    pub observation_id: String,
    pub status: DesktopAssistanceStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubmitDesktopAssistanceFrameRequest {
    pub observation_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub frame_seq: u64,
    pub input_version: u64,
    pub trigger: DesktopAssistanceTrigger,
    #[serde(default)]
    pub prompt_override: Option<String>,
    #[serde(default)]
    pub utterance_id: Option<String>,
    /// Raw JPEG bytes encoded as standard base64 (no `data:` prefix required, though stripped if present).
    pub image_base64_jpeg: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubmitDesktopAssistanceFrameResponse {
    pub observation_id: String,
    pub answer_id: String,
    pub answer_text: String,
    pub input_version: u64,
    pub remaining_images: u32,
    pub completed: bool,
    pub tts_available: bool,
    pub play_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DesktopAssistanceUtteranceResponse {
    pub utterance_id: String,
    pub text: String,
    pub duration_ms: u64,
    pub empty: bool,
    pub suspected_echo: bool,
    pub allow_auto_submit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CancelDesktopAssistanceTtsRequest {
    pub observation_id: String,
    pub play_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CancelDesktopAssistanceTtsResponse {
    pub cancelled: bool,
}

/// Client-to-host JSON frames on the authenticated desktop-assistance TTS WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TtsClientMessage {
    Start {
        observation_id: String,
        answer_id: String,
        play_generation: u64,
    },
    Cancel {
        play_generation: u64,
    },
}

/// Host-to-client JSON frames on the authenticated desktop-assistance TTS WebSocket.
/// Binary frames carry 24 kHz mono 16-bit little-endian PCM audio chunks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TtsServerMessage {
    Ready {
        play_generation: u64,
        sample_rate_hz: u32,
    },
    Finish {
        play_generation: u64,
        billed_chars: u64,
    },
    Error {
        play_generation: u64,
        code: i32,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tts_messages_round_trip() {
        let start = TtsClientMessage::Start {
            observation_id: "obs-1".into(),
            answer_id: "ans-1".into(),
            play_generation: 3,
        };
        let encoded = serde_json::to_string(&start).unwrap();
        assert!(encoded.contains("\"type\":\"start\""));
        assert_eq!(
            serde_json::from_str::<TtsClientMessage>(&encoded).unwrap(),
            start
        );

        let finish = TtsServerMessage::Finish {
            play_generation: 3,
            billed_chars: 42,
        };
        let encoded = serde_json::to_string(&finish).unwrap();
        assert_eq!(
            serde_json::from_str::<TtsServerMessage>(&encoded).unwrap(),
            finish
        );
    }
}
