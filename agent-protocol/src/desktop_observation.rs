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
}

/// Device daemon → central host push notification revoking observation.
/// `controller_connection_id == None` revokes every active observation on the
/// device (for example secure desktop or device-wide policy revocation).
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct DesktopObservationStateChangedPayload {
    pub controller_connection_id: Option<String>,
    pub connection_epoch: Option<String>,
    pub reason: DesktopObservationRevokeReason,
    pub ai_agent_revision: u64,
    pub computer_use_revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_round_trip_and_unknown_reasons_fail_closed() {
        let verified = DesktopObservationVerifiedPayload {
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

        assert!(serde_json::from_str::<DesktopObservationDenyReason>("\"future_reason\"").is_err());
        assert!(
            serde_json::from_str::<DesktopObservationRevokeReason>("\"future_revoke\"").is_err()
        );
    }
}
