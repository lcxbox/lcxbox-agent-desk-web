//! Shared wire contracts for desktop assistance sessions across Manager, OSS signal,
//! Web, Android, and iOS control ends.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

pub const DEFAULT_MAX_DURATION_SECS: u32 = 300;
pub const DEFAULT_MAX_IMAGES: u32 = 10;
pub const DEFAULT_MIN_IMAGE_INTERVAL_SECS: u32 = 5;
pub const DEFAULT_LEASE_RENEW_SECS: u32 = 12;
pub const DEFAULT_LEASE_TTL_SECS: u32 = 30;
pub const MAX_JPEG_BYTES: usize = 400_000;
pub const MAX_FRAME_MULTIPART_BYTES: usize = MAX_JPEG_BYTES + 64 * 1024;
pub const TTS_PCM_HEADER_BYTES: usize = 8;
pub const MAX_IMAGE_DIMENSION: u32 = 4096;
pub const MAX_PROMPT_BYTES: usize = 4096;
pub const MAX_WAV_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ANNOTATIONS: usize = 8;
pub const MAX_ANNOTATION_LABEL_CHARS: usize = 80;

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
pub enum DesktopAssistanceAnnotationKind {
    Box,
    Point,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopAssistanceAnnotation {
    /// Deterministic per-round identifier derived from `order` (e.g. `"a1"`).
    pub id: String,
    /// Display order in `1..=8`.
    pub order: u8,
    pub kind: DesktopAssistanceAnnotationKind,
    pub label: String,
    /// Normalized permille coordinates in `0..=1000`.
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Host-enforced execution scope for a collaboration root conversation.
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
pub enum CollaborationExecutionScope {
    Executable,
    ExplainOnly,
}

/// A user-selected input on an authenticated remote-desktop connection.
/// The host derives the owner, device, conversation and request identity.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct DesktopInput {
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub execution_scope: CollaborationExecutionScope,
    pub mode_revision: i64,
    pub control_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utterance_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DesktopScope {
    pub execution_scope: CollaborationExecutionScope,
    pub mode_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DesktopPreviewRequest {
    pub device_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub conversation_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DesktopControlAction {
    Status,
    SetScope,
    Pause,
    Resume,
    EmergencyStop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DesktopControlRequest {
    pub device_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub conversation_id: String,
    pub action: DesktopControlAction,
    pub execution_scope: CollaborationExecutionScope,
    pub expected_mode_revision: i64,
    pub expected_control_revision: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DesktopControlView {
    pub execution_scope: CollaborationExecutionScope,
    pub mode_revision: i64,
    pub control_revision: i64,
    pub paused: bool,
}

impl Default for DesktopControlView {
    fn default() -> Self {
        Self {
            execution_scope: CollaborationExecutionScope::Executable,
            mode_revision: 0,
            control_revision: 0,
            paused: false,
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopActionBinding {
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub conversation_id: String,
    pub mode_revision: i64,
    pub control_revision: i64,
}

impl DesktopInput {
    pub fn binding(&self, conversation_id: &str) -> DesktopActionBinding {
        DesktopActionBinding {
            controller_connection_id: self.controller_connection_id.clone(),
            connection_epoch: self.connection_epoch.clone(),
            conversation_id: conversation_id.to_owned(),
            mode_revision: self.mode_revision,
            control_revision: self.control_revision,
        }
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct InterruptDesktopActionsPayload {
    pub binding: DesktopActionBinding,
    pub scope_only: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopActionsInterruptedPayload {
    pub applied: bool,
}

#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaRead, SchemaWrite, ToSchema,
)]
pub struct DesktopAnnotations {
    pub frame_ref_id: String,
    pub items: Vec<DesktopAssistanceAnnotation>,
}

/// Origin classification for one collaboration input turn.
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
pub enum CollaborationInputKind {
    OwnerNewRequest,
    OwnerFollowUp,
    AutoObservationUpdate,
}

/// Immutable per-request binding linking owner, live remote connection,
/// observation source, execution generation, and mode revision.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CollaborationBinding {
    pub owner_user_id: String,
    pub device_id: String,
    pub root_conversation_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub device_connection_generation: u64,
    pub observation_id: String,
    pub source_generation: u64,
    pub execution_generation: u64,
    pub mode_revision: i64,
    pub request_id: String,
}

impl CollaborationBinding {
    pub fn validate(&self) -> Result<(), &'static str> {
        for (value, err) in [
            (&self.owner_user_id, "missing_owner_user_id"),
            (&self.device_id, "missing_device_id"),
            (&self.root_conversation_id, "missing_root_conversation_id"),
            (
                &self.controller_connection_id,
                "missing_controller_connection_id",
            ),
            (&self.connection_epoch, "missing_connection_epoch"),
            (&self.observation_id, "missing_observation_id"),
            (&self.request_id, "missing_request_id"),
        ] {
            if value.trim().is_empty() {
                return Err(err);
            }
        }
        if self.device_connection_generation == 0 {
            return Err("invalid_device_connection_generation");
        }
        if self.source_generation == 0 {
            return Err("invalid_source_generation");
        }
        if self.execution_generation == 0 {
            return Err("invalid_execution_generation");
        }
        if self.mode_revision < 1 {
            return Err("invalid_mode_revision");
        }
        Ok(())
    }

    pub fn matches_expected(&self, expected: &Self) -> bool {
        self.validate().is_ok() && expected.validate().is_ok() && self == expected
    }
}

/// Enforcement checkpoints where a collaboration request binding must be re-verified.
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
pub enum CollaborationBindingCheckpoint {
    Admit,
    QueueActivate,
    ModelEgress,
    ToolDispatch,
    ApprovalResume,
    FinalDelivery,
}

/// Optional normalized permille focus rectangle drawn by the owner.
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
pub struct DesktopAssistanceFocusRegion {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl DesktopAssistanceFocusRegion {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.width == 0 || self.height == 0 {
            return Err("empty_focus_region");
        }
        if self.x > 1000
            || self.y > 1000
            || self.x.saturating_add(self.width) > 1000
            || self.y.saturating_add(self.height) > 1000
        {
            return Err("focus_region_out_of_bounds");
        }
        Ok(())
    }
}

/// Short-lived reference to an uploaded collaboration frame; raw image bytes
/// never persist inside session JSON or main-request queue rows.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub struct EphemeralCollaborationFrameRef {
    pub frame_ref_id: String,
    pub observation_id: String,
    pub frame_seq: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub video_source_key: Option<String>,
    pub expires_at_unix_ms: i64,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InitCollaborationSessionRequest {
    pub device_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub execution_scope: CollaborationExecutionScope,
    #[serde(default)]
    pub approval_mode: Option<crate::ai_agent::approval_mode::AgentApprovalMode>,
    #[serde(default)]
    pub client_conversation_id: Option<String>,
    #[serde(default)]
    pub confirmed_no_review_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InitCollaborationSessionResponse {
    pub root_conversation_id: String,
    pub device_id: String,
    pub execution_scope: CollaborationExecutionScope,
    pub mode_revision: i64,
    pub start_generation: u64,
    #[serde(default)]
    pub observation_id: Option<String>,
    pub source_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateCollaborationScopeRequest {
    pub root_conversation_id: String,
    pub device_id: String,
    pub expected_mode_revision: i64,
    pub execution_scope: CollaborationExecutionScope,
    #[serde(default)]
    pub approval_mode: Option<crate::ai_agent::approval_mode::AgentApprovalMode>,
    #[serde(default)]
    pub confirmed_no_review_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateCollaborationScopeResponse {
    pub root_conversation_id: String,
    pub execution_scope: CollaborationExecutionScope,
    pub mode_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueDesktopAssistanceTtsTicketRequest {
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub observation_id: String,
    pub root_conversation_id: String,
    pub turn_id: String,
    pub message_id: String,
    pub play_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IssueDesktopAssistanceTtsTicketResponse {
    pub ticket: String,
    pub expires_at_unix_ms: i64,
    pub observation_id: String,
    pub play_generation: u64,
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
    pub annotations_supported: bool,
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
            annotations_supported: false,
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
    pub request_id: String,
    pub input_kind: CollaborationInputKind,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub frame_seq: u64,
    pub input_version: u64,
    pub trigger: DesktopAssistanceTrigger,
    #[serde(default)]
    pub prompt_override: Option<String>,
    #[serde(default)]
    pub utterance_id: Option<String>,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub include_annotations: bool,
    #[serde(default)]
    pub user_focus_region: Option<DesktopAssistanceFocusRegion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubmitDesktopAssistanceFrameResponse {
    pub observation_id: String,
    pub request_id: String,
    pub input_kind: CollaborationInputKind,
    pub frame_ref: EphemeralCollaborationFrameRef,
    pub input_version: u64,
    pub remaining_images: u32,
    pub completed: bool,
    pub tts_available: bool,
    pub play_generation: u64,
    #[serde(default)]
    pub root_conversation_id: Option<String>,
    #[serde(default)]
    pub execution_scope: Option<CollaborationExecutionScope>,
    #[serde(default)]
    pub mode_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<i64>,
}

/// Optional collaboration metadata carried on `AiAgentAsk` when the remote-desktop
/// AI Collaboration panel submits a turn into its dedicated device-bound root session.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CollaborationAskContext {
    pub observation_id: String,
    pub request_id: String,
    pub input_kind: CollaborationInputKind,
    pub mode_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_focus_region: Option<DesktopAssistanceFocusRegion>,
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
    #[serde(default)]
    pub playback_id: Option<String>,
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
        playback_id: String,
        #[serde(default)]
        sentence_seq: u32,
        play_generation: u64,
        #[serde(default)]
        turn_id: Option<String>,
        #[serde(default)]
        message_id: Option<String>,
    },
    Cancel {
        playback_id: String,
        play_generation: u64,
    },
    /// Confirms the client has finished draining all queued local PCM for this playback.
    Drained {
        playback_id: String,
        play_generation: u64,
    },
}

/// Host-to-client JSON frames on the authenticated desktop-assistance TTS WebSocket.
/// Binary frames carry an 8-byte big-endian `play_generation` prefix followed by
/// 24 kHz mono 16-bit little-endian PCM audio bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TtsServerMessage {
    Ready {
        playback_id: String,
        play_generation: u64,
        sample_rate_hz: u32,
    },
    Finish {
        playback_id: String,
        sentence_seq: u32,
        play_generation: u64,
        billed_chars: u64,
    },
    Revoked {
        playback_id: String,
        play_generation: u64,
        reason: String,
    },
    Error {
        playback_id: String,
        play_generation: u64,
        code: i32,
        message: String,
    },
}

/// Encode a TTS PCM binary frame with an 8-byte big-endian `play_generation` header.
pub fn encode_tts_pcm_frame(play_generation: u64, pcm: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(TTS_PCM_HEADER_BYTES + pcm.len());
    frame.extend_from_slice(&play_generation.to_be_bytes());
    frame.extend_from_slice(pcm);
    frame
}

/// Decode a TTS PCM binary frame into `(play_generation, pcm_bytes)`.
pub fn decode_tts_pcm_frame(frame: &[u8]) -> Option<(u64, &[u8])> {
    let (header, pcm) = frame.split_at_checked(TTS_PCM_HEADER_BYTES)?;
    let bytes: [u8; TTS_PCM_HEADER_BYTES] = header.try_into().ok()?;
    Some((u64::from_be_bytes(bytes), pcm))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tts_messages_round_trip_with_five_layer_identifiers() {
        let start = TtsClientMessage::Start {
            observation_id: "obs-1".into(),
            answer_id: "ans-1".into(),
            playback_id: "pb-1".into(),
            sentence_seq: 0,
            play_generation: 3,
            turn_id: Some("turn-1".into()),
            message_id: Some("msg-1".into()),
        };
        let encoded = serde_json::to_string(&start).unwrap();
        assert!(encoded.contains("\"type\":\"start\""));
        assert_eq!(
            serde_json::from_str::<TtsClientMessage>(&encoded).unwrap(),
            start
        );

        let cancel = TtsClientMessage::Cancel {
            playback_id: "pb-1".into(),
            play_generation: 3,
        };
        assert_eq!(
            serde_json::from_str::<TtsClientMessage>(&serde_json::to_string(&cancel).unwrap())
                .unwrap(),
            cancel
        );

        let drained = TtsClientMessage::Drained {
            playback_id: "pb-1".into(),
            play_generation: 3,
        };
        assert_eq!(
            serde_json::from_str::<TtsClientMessage>(&serde_json::to_string(&drained).unwrap())
                .unwrap(),
            drained
        );

        let ready = TtsServerMessage::Ready {
            playback_id: "pb-1".into(),
            play_generation: 3,
            sample_rate_hz: 24_000,
        };
        assert_eq!(
            serde_json::from_str::<TtsServerMessage>(&serde_json::to_string(&ready).unwrap())
                .unwrap(),
            ready
        );

        let finish = TtsServerMessage::Finish {
            playback_id: "pb-1".into(),
            sentence_seq: 0,
            play_generation: 3,
            billed_chars: 42,
        };
        assert_eq!(
            serde_json::from_str::<TtsServerMessage>(&serde_json::to_string(&finish).unwrap())
                .unwrap(),
            finish
        );

        let revoked = TtsServerMessage::Revoked {
            playback_id: "pb-1".into(),
            play_generation: 3,
            reason: "observation_revoked".into(),
        };
        assert_eq!(
            serde_json::from_str::<TtsServerMessage>(&serde_json::to_string(&revoked).unwrap())
                .unwrap(),
            revoked
        );

        let err = TtsServerMessage::Error {
            playback_id: "pb-1".into(),
            play_generation: 3,
            code: 137,
            message: "cancelled".into(),
        };
        assert_eq!(
            serde_json::from_str::<TtsServerMessage>(&serde_json::to_string(&err).unwrap())
                .unwrap(),
            err
        );
    }

    #[test]
    fn tts_pcm_frame_round_trips_big_endian_generation_header() {
        let pcm = [0x01u8, 0x02, 0x03, 0x04];
        let frame = encode_tts_pcm_frame(0x0102_0304_0506_0708, &pcm);
        assert_eq!(&frame[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            decode_tts_pcm_frame(&frame),
            Some((0x0102_0304_0506_0708, &pcm[..]))
        );
        assert_eq!(decode_tts_pcm_frame(&frame[..7]), None);
    }

    #[test]
    fn frame_multipart_meta_and_response_round_trip() {
        assert_eq!(MAX_JPEG_BYTES, 400_000);
        assert_eq!(MAX_FRAME_MULTIPART_BYTES, 400_000 + 64 * 1024);

        let req: SubmitDesktopAssistanceFrameRequest = serde_json::from_value(serde_json::json!({
            "observation_id": "obs-1",
            "request_id": "req-1",
            "input_kind": "owner_new_request",
            "controller_connection_id": "ctrl-1",
            "connection_epoch": "ep-1",
            "frame_seq": 1,
            "input_version": 1,
            "trigger": "initial",
            "width": 640,
            "height": 360,
            "user_focus_region": { "x": 100, "y": 200, "width": 300, "height": 150 }
        }))
        .unwrap();
        assert!(!req.include_annotations);
        assert_eq!(req.input_kind, CollaborationInputKind::OwnerNewRequest);
        req.user_focus_region.unwrap().validate().unwrap();
        let serialized = serde_json::to_value(&req).unwrap();
        assert!(serialized.get("image_base64_jpeg").is_none());

        let resp = SubmitDesktopAssistanceFrameResponse {
            observation_id: "obs-1".into(),
            request_id: "req-1".into(),
            input_kind: CollaborationInputKind::OwnerNewRequest,
            frame_ref: EphemeralCollaborationFrameRef {
                frame_ref_id: "frame-1".into(),
                observation_id: "obs-1".into(),
                frame_seq: 4,
                width: 1280,
                height: 720,
                video_source_key: Some("display-0".into()),
                expires_at_unix_ms: 99_999,
                request_id: "req-1".into(),
            },
            input_version: 1,
            remaining_images: 9,
            completed: false,
            tts_available: true,
            play_generation: 2,
            root_conversation_id: Some("root-1".into()),
            execution_scope: Some(CollaborationExecutionScope::ExplainOnly),
            mode_revision: Some(1),
            expires_at_unix_ms: Some(123_456),
        };
        let encoded = serde_json::to_string(&resp).unwrap();
        assert_eq!(
            serde_json::from_str::<SubmitDesktopAssistanceFrameResponse>(&encoded).unwrap(),
            resp
        );
    }

    #[test]
    fn collaboration_binding_and_focus_region_validate_strictly() {
        let binding = CollaborationBinding {
            owner_user_id: "owner-1".into(),
            device_id: "dev-1".into(),
            root_conversation_id: "root-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            device_connection_generation: 1,
            observation_id: "obs-1".into(),
            source_generation: 2,
            execution_generation: 3,
            mode_revision: 1,
            request_id: "req-1".into(),
        };
        binding.validate().unwrap();
        assert!(binding.matches_expected(&binding.clone()));
        let mut altered = binding.clone();
        altered.mode_revision = 2;
        assert!(!binding.matches_expected(&altered));
        altered.mode_revision = 0;
        assert!(altered.validate().is_err());

        assert!(
            DesktopAssistanceFocusRegion {
                x: 0,
                y: 0,
                width: 1000,
                height: 1000,
            }
            .validate()
            .is_ok()
        );
        assert!(
            DesktopAssistanceFocusRegion {
                x: 900,
                y: 0,
                width: 200,
                height: 100,
            }
            .validate()
            .is_err()
        );
        assert!(
            DesktopAssistanceFocusRegion {
                x: 10,
                y: 10,
                width: 0,
                height: 10,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn collaboration_session_dtos_round_trip() {
        let init_req = InitCollaborationSessionRequest {
            device_id: "dev-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "ep-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            client_conversation_id: Some("conv-1".into()),
            approval_mode: None,
            confirmed_no_review_id: None,
        };
        assert_eq!(
            serde_json::from_str::<InitCollaborationSessionRequest>(
                &serde_json::to_string(&init_req).unwrap()
            )
            .unwrap(),
            init_req
        );

        let init_resp = InitCollaborationSessionResponse {
            root_conversation_id: "root-1".into(),
            device_id: "dev-1".into(),
            execution_scope: CollaborationExecutionScope::Executable,
            mode_revision: 1,
            start_generation: 1,
            observation_id: Some("obs-1".into()),
            source_generation: 2,
        };
        assert_eq!(
            serde_json::from_str::<InitCollaborationSessionResponse>(
                &serde_json::to_string(&init_resp).unwrap()
            )
            .unwrap(),
            init_resp
        );

        let upd_req = UpdateCollaborationScopeRequest {
            root_conversation_id: "root-1".into(),
            device_id: "dev-1".into(),
            expected_mode_revision: 1,
            execution_scope: CollaborationExecutionScope::ExplainOnly,
            approval_mode: None,
            confirmed_no_review_id: None,
        };
        assert_eq!(
            serde_json::from_str::<UpdateCollaborationScopeRequest>(
                &serde_json::to_string(&upd_req).unwrap()
            )
            .unwrap(),
            upd_req
        );

        let upd_resp = UpdateCollaborationScopeResponse {
            root_conversation_id: "root-1".into(),
            execution_scope: CollaborationExecutionScope::ExplainOnly,
            mode_revision: 2,
        };
        assert_eq!(
            serde_json::from_str::<UpdateCollaborationScopeResponse>(
                &serde_json::to_string(&upd_resp).unwrap()
            )
            .unwrap(),
            upd_resp
        );

        let ticket_req = IssueDesktopAssistanceTtsTicketRequest {
            controller_connection_id: "controller".into(),
            connection_epoch: "epoch".into(),
            observation_id: "obs-1".into(),
            root_conversation_id: "root-1".into(),
            turn_id: "turn-1".into(),
            message_id: "msg-1".into(),
            play_generation: 4,
        };
        assert_eq!(
            serde_json::from_str::<IssueDesktopAssistanceTtsTicketRequest>(
                &serde_json::to_string(&ticket_req).unwrap()
            )
            .unwrap(),
            ticket_req
        );

        let ticket_resp = IssueDesktopAssistanceTtsTicketResponse {
            ticket: "ticket-abc".into(),
            expires_at_unix_ms: 123_456,
            observation_id: "obs-1".into(),
            play_generation: 4,
        };
        assert_eq!(
            serde_json::from_str::<IssueDesktopAssistanceTtsTicketResponse>(
                &serde_json::to_string(&ticket_resp).unwrap()
            )
            .unwrap(),
            ticket_resp
        );
    }
}
