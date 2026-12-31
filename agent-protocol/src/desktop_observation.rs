//! Shared wire contracts for live remote-desktop AI observation gating.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

/// Central host → device daemon request verifying that one live remote-desktop
/// session still permits desktop assistance observation.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopObservationVerifyPayload {
    pub controller_connection_id: String,
    pub connection_epoch: String,
}

/// Closed reason enum describing why a device denied desktop observation.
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
pub enum DesktopObservationDenyReason {
    InvalidSource,
    UpstreamMismatch,
    SessionNotFound,
    EpochMismatch,
    UnsupportedPurpose,
    NotOwnerFull,
    NoActiveVideo,
    MediaPaused,
    SecureDesktopActive,
    AiAgentDisabled,
    ScreenCaptureDisabled,
    ObservationDisabled,
    ApplicationScopeRestricted,
}

/// Device daemon → central host response to `VerifyDesktopObservation`.
/// Both allowed and denied outcomes share this type and the request id.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopObservationVerifiedPayload {
    pub revocation_generation: u64,
    pub allowed: bool,
    pub reason: Option<DesktopObservationDenyReason>,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub ai_agent_revision: u64,
    pub computer_use_revision: u64,
    pub video_source_key: Option<String>,
}

/// Closed reason enum describing why active desktop observation was revoked.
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
pub enum DesktopObservationRevokeReason {
    SessionClosed,
    MediaPaused,
    SecureDesktopActive,
    PolicyRevoked,
    VideoSourceChanged,
    SensitiveContentDetected,
}

/// Device daemon → central host push notification revoking observation.
/// `controller_connection_id == None` revokes every active observation on the
/// device (for example secure desktop or device-wide policy revocation).
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopObservationStateChangedPayload {
    pub revocation_generation: u64,
    pub controller_connection_id: Option<String>,
    pub connection_epoch: Option<String>,
    pub reason: DesktopObservationRevokeReason,
    pub ai_agent_revision: u64,
    pub computer_use_revision: u64,
}

/// Closed reason enum describing why a device denied displaying collaboration annotations.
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
pub enum CollaborationAnnotationDenyReason {
    InvalidSource,
    UpstreamMismatch,
    SessionNotFound,
    EpochMismatch,
    OwnerMismatch,
    VideoSourceChanged,
    SecureDesktopActive,
    AnnotationsDisabled,
    InvalidPayload,
    Expired,
}

/// Central host → device daemon request to render or clear transient
/// collaboration annotations on the controlled desktop overlay.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DisplayCollaborationAnnotationPayload {
    pub owner_user_id: String,
    pub controller_connection_id: String,
    pub connection_epoch: String,
    pub video_source_key: String,
    pub display_key: String,
    pub source_generation: u64,
    pub ttl_ms: u32,
    pub annotations: Vec<crate::desktop_assistance::DesktopAssistanceAnnotation>,
    pub clear: bool,
}

/// Device daemon → central host response to `DisplayCollaborationAnnotation`.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct CollaborationAnnotationDisplayedPayload {
    pub applied: bool,
    pub reason: Option<CollaborationAnnotationDenyReason>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_round_trip_and_unknown_reasons_fail_closed() {
        let verified = DesktopObservationVerifiedPayload {
            revocation_generation: 0,
            allowed: false,
            reason: Some(DesktopObservationDenyReason::ApplicationScopeRestricted),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "epoch-1".into(),
            ai_agent_revision: 3,
            computer_use_revision: 7,
            video_source_key: None,
        };
        let json = serde_json::to_string(&verified).unwrap();
        assert!(json.contains("\"application_scope_restricted\""));
        let back: DesktopObservationVerifiedPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, verified);

        let revoked = DesktopObservationStateChangedPayload {
            revocation_generation: 0,
            controller_connection_id: None,
            connection_epoch: None,
            reason: DesktopObservationRevokeReason::SecureDesktopActive,
            ai_agent_revision: 3,
            computer_use_revision: 7,
        };
        let rjson = serde_json::to_string(&revoked).unwrap();
        assert!(rjson.contains("\"secure_desktop_active\""));
        let rback: DesktopObservationStateChangedPayload = serde_json::from_str(&rjson).unwrap();
        assert_eq!(rback, revoked);

        let sensitive =
            serde_json::to_string(&DesktopObservationRevokeReason::SensitiveContentDetected)
                .unwrap();
        assert_eq!(sensitive, "\"sensitive_content_detected\"");
        assert_eq!(
            serde_json::from_str::<DesktopObservationRevokeReason>(&sensitive).unwrap(),
            DesktopObservationRevokeReason::SensitiveContentDetected
        );

        let disp = DisplayCollaborationAnnotationPayload {
            owner_user_id: "user-1".into(),
            controller_connection_id: "ctrl-1".into(),
            connection_epoch: "epoch-1".into(),
            video_source_key: "display-0".into(),
            display_key: "primary".into(),
            source_generation: 2,
            ttl_ms: 4000,
            annotations: vec![crate::desktop_assistance::DesktopAssistanceAnnotation {
                id: "a1".into(),
                order: 1,
                kind: crate::desktop_assistance::DesktopAssistanceAnnotationKind::Box,
                label: "Save".into(),
                x: 100,
                y: 200,
                width: 120,
                height: 40,
            }],
            clear: false,
        };
        let djson = serde_json::to_string(&disp).unwrap();
        assert_eq!(
            serde_json::from_str::<DisplayCollaborationAnnotationPayload>(&djson).unwrap(),
            disp
        );
        let cfg = wincode::config::Configuration::default();
        let dbytes = wincode::config::serialize(&disp, cfg).unwrap();
        assert_eq!(
            wincode::config::deserialize::<DisplayCollaborationAnnotationPayload, _>(&dbytes, cfg)
                .unwrap(),
            disp
        );

        let displayed = CollaborationAnnotationDisplayedPayload {
            applied: false,
            reason: Some(CollaborationAnnotationDenyReason::VideoSourceChanged),
        };
        let disp_reply_json = serde_json::to_string(&displayed).unwrap();
        assert_eq!(
            serde_json::from_str::<CollaborationAnnotationDisplayedPayload>(&disp_reply_json)
                .unwrap(),
            displayed
        );

        assert!(serde_json::from_str::<DesktopObservationDenyReason>("\"future_reason\"").is_err());
        assert!(
            serde_json::from_str::<DesktopObservationRevokeReason>("\"future_revoke\"").is_err()
        );
        assert!(
            serde_json::from_str::<CollaborationAnnotationDenyReason>("\"future_deny\"").is_err()
        );
    }
}
