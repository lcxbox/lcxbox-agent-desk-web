//! Extension contracts used by the signaling handler.

use super::*;
use async_trait::async_trait;

/// Build a short-lived, audience-bound withdrawal. It grants no capabilities.
pub fn desktop_interrupt_frame(
    id: &str,
    audience: &str,
    issuer: &str,
    actor: i32,
    device: Option<i32>,
    payload: &desk_agent_protocol::desktop_assistance::InterruptDesktopActionsPayload,
) -> Result<SignalingModel, serde_json::Error> {
    use desk_agent_protocol::authz::{
        AUTHORIZATION_BLOCK_VERSION, AuthorizationBlock, AuthorizedControlPayload, AuthzActor,
        AuthzDevice, ExecAdmissionPolicy,
    };
    let authz = AuthorizationBlock {
        version: AUTHORIZATION_BLOCK_VERSION,
        actor: AuthzActor {
            user_id: Some(actor),
        },
        device: AuthzDevice { device_id: device },
        issuer: issuer.into(),
        audience: audience.into(),
        request_id: id.into(),
        session_id: Some(payload.binding.conversation_id.clone()),
        scope: desk_agent_protocol::AgentScope {
            granted: Vec::new(),
            expires_at: None,
            policy_name: None,
        },
        orchestrator_grants: Vec::new(),
        max_risk: desk_agent_protocol::RiskLevel::Low,
        exec_admission_policy: ExecAdmissionPolicy::TemplateOnly,
        signature: None,
        expires_at: Some(format!(
            "{:.0}",
            jiff::Timestamp::now() + jiff::SignedDuration::from_secs(15)
        )),
        snapshot_input: None,
        file_recovery_registration: None,
    };
    let data = serde_json::to_value(AuthorizedControlPayload {
        inner: payload,
        authz,
    })?;
    Ok(SignalingModel::new(
        id,
        SignalingType::InterruptDesktopActions,
        None,
        None,
        Some(data),
        None,
    ))
}

/// One wire role per signaling discriminant. Streaming responses remain
/// responses even when their frames intentionally omit `response_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalingRole {
    Request,
    Response,
    Command,
    Notification,
    WebRtc,
    Meta,
}

/// Exhaustive role contract. Adding a variant without classifying it is a
/// compile error, while the accompanying iteration tests protect discriminants
/// and request/response separation.
pub fn signaling_role(t: SignalingType) -> SignalingRole {
    use SignalingRole::*;
    match t {
        SignalingType::SendHeartbeat
        | SignalingType::FetchConnections
        | SignalingType::RequestRemoteAccess
        | SignalingType::RequireControl
        | SignalingType::ReleaseControl
        | SignalingType::ChangeDisplaySettings
        | SignalingType::SetPrivateScreenVisibility
        | SignalingType::RequestSupportCode
        | SignalingType::UpdateRemoteAccessLock
        | SignalingType::TerminateRemotePeer
        | SignalingType::RetryMediaPipeline
        | SignalingType::ApplyRemoteSessionSettings
        | SignalingType::GetSystemInfo
        | SignalingType::ListFiles
        | SignalingType::DeleteFile
        | SignalingType::CreateDirectory
        | SignalingType::StartTerminal
        | SignalingType::ListTerminalCommands
        | SignalingType::InvokeAgentCapability
        | SignalingType::PreviewExecution
        | SignalingType::ResolveExecution
        | SignalingType::ExecuteEdgePlan
        | SignalingType::InvokeRemoteTool
        | SignalingType::GenerateTerminalCompletions
        | SignalingType::ControlExecution
        | SignalingType::DispatchComputerAction
        | SignalingType::CancelComputerAction
        | SignalingType::QueryComputerActionState
        | SignalingType::AskAiAgent
        | SignalingType::GetAiAgentCapabilities
        | SignalingType::UpdateAiAgentContext
        | SignalingType::UpdateAiAgentObjectContext
        | SignalingType::SelectAiAgentSession
        | SignalingType::QueryComputerActionTurn
        | SignalingType::ManageScheduledTasks
        | SignalingType::RequestDocumentPreviewPage
        | SignalingType::PrepareInputSnapshot
        | SignalingType::SealInputSnapshot
        | SignalingType::QueryInputSnapshot
        | SignalingType::ManageFileRecovery
        | SignalingType::StageComputerActionPayload
        | SignalingType::VerifyDesktopObservation
        | SignalingType::InterruptDesktopActions
        | SignalingType::DisplayCollaborationAnnotation => Request,

        SignalingType::HeartbeatAcknowledged
        | SignalingType::ConnectionsFetched
        | SignalingType::RemoteAccessInitialized
        | SignalingType::ControlAccepted
        | SignalingType::ControlDenied
        | SignalingType::ControlReleased
        | SignalingType::DisplaySettingsChanged
        | SignalingType::PrivateScreenVisibilitySet
        | SignalingType::SupportCodeIssued
        | SignalingType::RemoteAccessLockUpdated
        | SignalingType::RemotePeerTerminationResolved
        | SignalingType::MediaPipelineRetryCompleted
        | SignalingType::RemoteSessionSettingsApplied
        | SignalingType::SystemInfoRetrieved
        | SignalingType::FilesListed
        | SignalingType::FileDeleted
        | SignalingType::DirectoryCreated
        | SignalingType::TerminalStarted
        | SignalingType::TerminalCommandsListed
        | SignalingType::AgentCapabilityCompleted
        | SignalingType::ExecutionPreviewGenerated
        | SignalingType::ExecutionCompleted
        | SignalingType::EdgeExecutionCompleted
        | SignalingType::RemoteToolOutputUpdated
        | SignalingType::TerminalCompletionsGenerated
        | SignalingType::ExecutionStateReported
        | SignalingType::ComputerActionStarted
        | SignalingType::ComputerActionCompleted
        | SignalingType::ComputerActionStateReported
        | SignalingType::AiAgentUpdated
        | SignalingType::AiAgentCapabilitiesUpdated
        | SignalingType::AiAgentContextUpdated
        | SignalingType::AiAgentObjectContextUpdated
        | SignalingType::AiAgentSessionSelected
        | SignalingType::ComputerActionTurnStatus
        | SignalingType::ScheduledTasksManaged
        | SignalingType::DocumentPreviewPageUpdated
        | SignalingType::InputSnapshotPrepared
        | SignalingType::InputSnapshotSealed
        | SignalingType::InputSnapshotQueried
        | SignalingType::FileRecoveryManaged
        | SignalingType::ComputerActionPayloadStaged
        | SignalingType::DesktopObservationVerified
        | SignalingType::DesktopActionsInterrupted
        | SignalingType::CollaborationAnnotationDisplayed => Response,

        SignalingType::RevokeSupportCode
        | SignalingType::RevokeAccessGrant
        | SignalingType::CloseRemoteSession
        | SignalingType::UpdateAdaptiveVideoQuality
        | SignalingType::SendTerminalInput
        | SignalingType::ResizeTerminal
        | SignalingType::CloseTerminal
        | SignalingType::ReportAiAuditEvent
        | SignalingType::SyncCommandTemplates
        | SignalingType::SyncCommandBlocklist
        | SignalingType::CancelAiAgent
        | SignalingType::UpdateAiAgentSettings => Command,

        SignalingType::ConnectionRemoved
        | SignalingType::PrivateScreenStateChanged
        | SignalingType::AudioPlaybackFailed
        | SignalingType::MediaPipelineStateChanged
        | SignalingType::MediaCapabilitiesStateChanged
        | SignalingType::SystemAudioCaptureStateChanged
        | SignalingType::TerminalOutputProduced
        | SignalingType::TerminalClosed
        | SignalingType::DesktopSwitching
        | SignalingType::DesktopReady
        | SignalingType::ExecutionProgressUpdated
        | SignalingType::AiAgentProgressChanged
        | SignalingType::ComputerUseReadinessUpdated
        | SignalingType::DesktopObservationStateChanged => Notification,

        SignalingType::Offer | SignalingType::Answer | SignalingType::IceCandidate => WebRtc,
        SignalingType::Error | SignalingType::Unknown => Meta,
    }
}

/// Return the wire response type that completes a request. Requests with
/// multiple normal outcomes use the failure-shaped outcome for generic business
/// errors (`RequireControl` resolves to `ControlDenied`). One-way commands and
/// WebRTC standard frames return `None`.
pub fn response_type_for_request(t: SignalingType) -> Option<SignalingType> {
    Some(match t {
        SignalingType::ManageScheduledTasks => SignalingType::ScheduledTasksManaged,
        SignalingType::PrepareInputSnapshot => SignalingType::InputSnapshotPrepared,
        SignalingType::SealInputSnapshot => SignalingType::InputSnapshotSealed,
        SignalingType::QueryInputSnapshot => SignalingType::InputSnapshotQueried,
        SignalingType::ManageFileRecovery => SignalingType::FileRecoveryManaged,
        SignalingType::SendHeartbeat => SignalingType::HeartbeatAcknowledged,
        SignalingType::FetchConnections => SignalingType::ConnectionsFetched,
        SignalingType::RequestRemoteAccess => SignalingType::RemoteAccessInitialized,
        SignalingType::RequireControl => SignalingType::ControlDenied,
        SignalingType::ReleaseControl => SignalingType::ControlReleased,
        SignalingType::ChangeDisplaySettings => SignalingType::DisplaySettingsChanged,
        SignalingType::SetPrivateScreenVisibility => SignalingType::PrivateScreenVisibilitySet,
        SignalingType::RequestSupportCode => SignalingType::SupportCodeIssued,
        SignalingType::UpdateRemoteAccessLock => SignalingType::RemoteAccessLockUpdated,
        SignalingType::TerminateRemotePeer => SignalingType::RemotePeerTerminationResolved,
        SignalingType::RetryMediaPipeline => SignalingType::MediaPipelineRetryCompleted,
        SignalingType::ApplyRemoteSessionSettings => SignalingType::RemoteSessionSettingsApplied,
        SignalingType::GetSystemInfo => SignalingType::SystemInfoRetrieved,
        SignalingType::ListFiles => SignalingType::FilesListed,
        SignalingType::DeleteFile => SignalingType::FileDeleted,
        SignalingType::CreateDirectory => SignalingType::DirectoryCreated,
        SignalingType::StartTerminal => SignalingType::TerminalStarted,
        SignalingType::ListTerminalCommands => SignalingType::TerminalCommandsListed,
        SignalingType::InvokeAgentCapability => SignalingType::AgentCapabilityCompleted,
        SignalingType::PreviewExecution => SignalingType::ExecutionPreviewGenerated,
        SignalingType::ResolveExecution => SignalingType::ExecutionCompleted,
        SignalingType::ExecuteEdgePlan => SignalingType::EdgeExecutionCompleted,
        SignalingType::InvokeRemoteTool => SignalingType::RemoteToolOutputUpdated,
        SignalingType::GenerateTerminalCompletions => SignalingType::TerminalCompletionsGenerated,
        SignalingType::ControlExecution => SignalingType::ExecutionStateReported,
        SignalingType::DispatchComputerAction => SignalingType::ComputerActionCompleted,
        SignalingType::CancelComputerAction | SignalingType::QueryComputerActionState => {
            SignalingType::ComputerActionStateReported
        }
        SignalingType::QueryComputerActionTurn => SignalingType::ComputerActionTurnStatus,
        SignalingType::StageComputerActionPayload => SignalingType::ComputerActionPayloadStaged,
        SignalingType::VerifyDesktopObservation => SignalingType::DesktopObservationVerified,
        SignalingType::InterruptDesktopActions => SignalingType::DesktopActionsInterrupted,
        SignalingType::DisplayCollaborationAnnotation => {
            SignalingType::CollaborationAnnotationDisplayed
        }
        SignalingType::AskAiAgent => SignalingType::AiAgentUpdated,
        SignalingType::GetAiAgentCapabilities => SignalingType::AiAgentCapabilitiesUpdated,
        SignalingType::UpdateAiAgentContext => SignalingType::AiAgentContextUpdated,
        SignalingType::UpdateAiAgentObjectContext => SignalingType::AiAgentObjectContextUpdated,
        SignalingType::SelectAiAgentSession => SignalingType::AiAgentSessionSelected,
        SignalingType::RequestDocumentPreviewPage => SignalingType::DocumentPreviewPageUpdated,
        _ => return None,
    })
}

/// All response types a request may produce. The first item is not used as a
/// generic error choice; callers that synthesize business errors use
/// [`response_type_for_request`].
pub fn response_types_for_request(t: SignalingType) -> &'static [SignalingType] {
    use SignalingType::*;
    match t {
        ManageScheduledTasks => &[ScheduledTasksManaged],
        PrepareInputSnapshot => &[InputSnapshotPrepared],
        SealInputSnapshot => &[InputSnapshotSealed],
        QueryInputSnapshot => &[InputSnapshotQueried],
        ManageFileRecovery => &[FileRecoveryManaged],
        SendHeartbeat => &[HeartbeatAcknowledged],
        FetchConnections => &[ConnectionsFetched],
        RequestRemoteAccess => &[RemoteAccessInitialized],
        RequireControl => &[ControlAccepted, ControlDenied],
        ReleaseControl => &[ControlReleased],
        ChangeDisplaySettings => &[DisplaySettingsChanged],
        SetPrivateScreenVisibility => &[PrivateScreenVisibilitySet],
        RequestSupportCode => &[SupportCodeIssued],
        UpdateRemoteAccessLock => &[RemoteAccessLockUpdated],
        TerminateRemotePeer => &[RemotePeerTerminationResolved],
        RetryMediaPipeline => &[MediaPipelineRetryCompleted],
        ApplyRemoteSessionSettings => &[RemoteSessionSettingsApplied],
        GetSystemInfo => &[SystemInfoRetrieved],
        ListFiles => &[FilesListed],
        DeleteFile => &[FileDeleted],
        CreateDirectory => &[DirectoryCreated],
        StartTerminal => &[TerminalStarted],
        ListTerminalCommands => &[TerminalCommandsListed],
        InvokeAgentCapability => &[AgentCapabilityCompleted],
        PreviewExecution => &[ExecutionPreviewGenerated],
        ResolveExecution => &[ExecutionCompleted],
        ExecuteEdgePlan => &[EdgeExecutionCompleted],
        InvokeRemoteTool => &[RemoteToolOutputUpdated],
        GenerateTerminalCompletions => &[TerminalCompletionsGenerated],
        ControlExecution => &[ExecutionStateReported],
        DispatchComputerAction => &[ComputerActionStarted, ComputerActionCompleted],
        CancelComputerAction | QueryComputerActionState => &[ComputerActionStateReported],
        AskAiAgent => &[AiAgentUpdated],
        GetAiAgentCapabilities => &[AiAgentCapabilitiesUpdated],
        UpdateAiAgentContext => &[AiAgentContextUpdated],
        UpdateAiAgentObjectContext => &[AiAgentObjectContextUpdated],
        SelectAiAgentSession => &[AiAgentSessionSelected],
        RequestDocumentPreviewPage => &[DocumentPreviewPageUpdated],
        QueryComputerActionTurn => &[ComputerActionTurnStatus],
        StageComputerActionPayload => &[ComputerActionPayloadStaged],
        VerifyDesktopObservation => &[DesktopObservationVerified],
        InterruptDesktopActions => &[DesktopActionsInterrupted],
        DisplayCollaborationAnnotation => &[CollaborationAnnotationDisplayed],
        _ => &[],
    }
}

#[cfg(test)]
mod signaling_contract_tests {
    use super::*;
    use std::collections::HashSet;
    use strum::IntoEnumIterator;

    #[test]
    fn terminal_signaling_keeps_only_command_completion_in_the_ai_range() {
        for tag in 617_i32..=619 {
            assert!(SignalingType::from_repr(tag).is_none());
            let decoded = serde_json::from_str::<SignalingType>(&tag.to_string()).unwrap();
            assert_eq!(decoded, SignalingType::Unknown);
            assert_eq!(signaling_role(decoded), SignalingRole::Meta);
            assert!(response_types_for_request(decoded).is_empty());
            assert!(wincode::deserialize::<SignalingType>(&tag.to_le_bytes()).is_err());
        }
        let request = SignalingType::GenerateTerminalCompletions;
        let response = SignalingType::TerminalCompletionsGenerated;
        assert_eq!(request as i32, 620);
        assert_eq!(response as i32, 621);
        assert_eq!(response_types_for_request(request), &[response]);
    }

    #[test]
    fn collaboration_annotation_signaling_contract_is_request_response_pair() {
        let request = SignalingType::DisplayCollaborationAnnotation;
        let response = SignalingType::CollaborationAnnotationDisplayed;
        assert_eq!(request as i32, 665);
        assert_eq!(response as i32, 666);
        assert_eq!(signaling_role(request), SignalingRole::Request);
        assert_eq!(signaling_role(response), SignalingRole::Response);
        assert_eq!(response_type_for_request(request), Some(response));
        assert_eq!(response_types_for_request(request), &[response]);
    }

    #[test]
    fn desktop_interrupt_requires_a_dedicated_response() {
        let request = SignalingType::InterruptDesktopActions;
        let response = SignalingType::DesktopActionsInterrupted;
        assert_eq!(request as i32, 667);
        assert_eq!(response as i32, 668);
        assert_eq!(signaling_role(request), SignalingRole::Request);
        assert_eq!(signaling_role(response), SignalingRole::Response);
        assert_eq!(response_type_for_request(request), Some(response));
        assert_eq!(response_types_for_request(request), &[response]);
    }

    #[test]
    fn every_discriminant_is_unique_and_has_one_role() {
        let mut values = HashSet::new();
        for signaling_type in SignalingType::iter() {
            assert!(values.insert(signaling_type as i32));
            let _ = signaling_role(signaling_type);
        }
    }

    #[test]
    fn requests_declare_distinct_responses_and_all_responses_are_reachable() {
        let mut declared = HashSet::new();
        for request in
            SignalingType::iter().filter(|t| signaling_role(*t) == SignalingRole::Request)
        {
            let responses = response_types_for_request(request);
            assert!(
                !responses.is_empty(),
                "{request:?} has no declared response"
            );
            for response in responses {
                assert_ne!(request as i32, *response as i32);
                assert_eq!(signaling_role(*response), SignalingRole::Response);
                declared.insert(*response as i32);
            }
        }
        for response in
            SignalingType::iter().filter(|t| signaling_role(*t) == SignalingRole::Response)
        {
            assert!(
                declared.contains(&(response as i32)),
                "{response:?} is not declared by any request"
            );
        }
    }
}

// ====== Credential heartbeat policy ======

/// Stable reason classification for a manager credential that is no longer
/// usable. The reason remains server-side; hosts receive only the terminal or
/// suspended disposition through the error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialInvalidityReason {
    MissingToken,
    TokenExpired,
    MissingOwner,
    OwnerDeletingOrDeleted,
    Disabled,
    InactiveOwner,
    OwnerDeletionPending,
}

/// Result of revalidating the credential bound to the current manager WebSocket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialHeartbeatOutcome {
    Proof(crate::model::credential_heartbeat::ManagerCredentialHeartbeatProof),
    TerminalRevoked(CredentialInvalidityReason),
    Suspended(CredentialInvalidityReason),
    VersionRejected { message: String },
    SnapshotStale,
    BackendUnavailable,
}

#[async_trait]
pub trait CredentialHeartbeatAuthorizer: Send + Sync {
    async fn authorize_heartbeat(&self, state: &ConnectionState) -> CredentialHeartbeatOutcome;
}

/// Credential behavior is selected when a signaling handler is constructed.
/// Manager token connections cannot exist without their authorizer, while OSS
/// signal and cookie/control connections remain explicitly plain.
#[derive(Clone)]
pub enum CredentialPolicy {
    Plain,
    ManagerToken(Arc<dyn CredentialHeartbeatAuthorizer>),
}

// ====== DeviceCodeService trait ======

/// Trait for device code operations.
/// Signal implements this with SQLite DB.
/// Manager can return None (no device codes in manager).
pub trait DeviceCodeService: Send + Sync {
    fn get_or_create_device_code(
        &self,
        client_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<String>, DeskSignalFacadeError>> + Send;
}

/// A no-op implementation that always returns None
pub struct NoOpDeviceCodeService;

impl DeviceCodeService for NoOpDeviceCodeService {
    async fn get_or_create_device_code(
        &self,
        _client_id: &str,
    ) -> Result<Option<String>, DeskSignalFacadeError> {
        Ok(None)
    }
}

// ====== NodeTokenValidator trait ======

/// Trait for validating node tokens (e.g. manager API tokens).
pub trait NodeTokenValidator: Send + Sync {
    fn validate_node_token<'a>(
        &'a self,
        token: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>;
}

// ====== ControlFrameAuthorizer trait ======

/// Outcome of authorizing a control-end AI frame before it is relayed to the
/// host.
pub enum ControlFrameOutcome {
    /// Relay this (possibly wrapped) model to the peer.
    Forward(SignalingModel),
    /// Reject the frame; an error response is returned to the sender.
    Reject {
        code: DeskErrorCode,
        message: String,
    },
    /// The authorizer fully handled the frame; do **not** relay it to the peer.
    /// The manager uses this for `Diagnose` in the thin-edge model: instead of
    /// forwarding the question to the host, it runs the orchestration centrally
    /// (asking the host only for read-only evidence). The signal server never
    /// returns this (it has no authorizer), so its relay behaviour is unchanged.
    Handled,
}

/// The control-end AI frames the signaling handler routes through
/// [`ControlFrameAuthorizer`]. Membership is decided by signaling type alone, never
/// by `response_state`, so a frame cannot leave the authorizer path by carrying a
/// response state. Kept in lock-step with the handler's authorizer dispatch arm.
pub fn is_control_authorizer_frame(t: SignalingType) -> bool {
    matches!(
        t,
        SignalingType::InvokeAgentCapability
            | SignalingType::GenerateTerminalCompletions
            | SignalingType::PreviewExecution
            | SignalingType::ControlExecution
            | SignalingType::ResolveExecution
            | SignalingType::DispatchComputerAction
            | SignalingType::CancelComputerAction
            | SignalingType::QueryComputerActionState
            | SignalingType::AskAiAgent
            | SignalingType::CancelAiAgent
            | SignalingType::GetAiAgentCapabilities
            | SignalingType::UpdateAiAgentContext
            | SignalingType::UpdateAiAgentObjectContext
            | SignalingType::SelectAiAgentSession
            | SignalingType::RequestDocumentPreviewPage
            | SignalingType::ManageScheduledTasks
            | SignalingType::PrepareInputSnapshot
            | SignalingType::SealInputSnapshot
            | SignalingType::QueryInputSnapshot
            | SignalingType::ManageFileRecovery
            | SignalingType::StageComputerActionPayload
    )
}

/// Authorizes (and optionally wraps) the control-end AI frames listed by
/// [`is_control_authorizer_frame`] during relay. Each host implements it as its
/// central policy decision point: it resolves the actor (the sending `actor`
/// connection) and the target host (looked up in `connection_map`), requires the
/// actor to own the target device, then applies the device remote-access lock
/// and wraps the frame in an `AuthorizedControlPayload`.
///
/// The handler does not run its generic lock pre-check for these frames when an
/// authorizer is installed. It passes its lock admission as `remote_access`
/// instead, so the authorizer decides ownership before the lock and a non-owner
/// never learns the lock state; see [`admit_remote_access`].
///
/// A `Reject` for a request-type frame is answered with the request's registered
/// response type, the original `request_id` and the reject code; a `Reject` for a
/// command-type frame is dropped and logged.
pub trait ControlFrameAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        actor: &'a ConnectionState,
        connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
        remote_access: Option<&'a dyn RemoteAccessAdmissionAuthorizer>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ControlFrameOutcome> + Send + 'a>>;
}

/// Run the handler's remote-access lock admission for one frame from inside a
/// [`ControlFrameAuthorizer`]. A handler without a lock admission allows.
pub async fn admit_remote_access(
    remote_access: Option<&dyn RemoteAccessAdmissionAuthorizer>,
    actor: &ConnectionState,
    connection_map: &SharedConnectionMap,
    model: &SignalingModel,
) -> RemoteAccessAdmissionOutcome {
    match remote_access {
        Some(admission) => admission.authorize(actor, connection_map, model).await,
        None => RemoteAccessAdmissionOutcome::Allow,
    }
}

// ====== AccessGrantAuthorizer (RequestRemoteAccess capability-ceiling stamp) ======

/// Outcome of authorizing a `RequestRemoteAccess` before it is relayed to the host.
pub enum RequestRemoteOutcome {
    /// Relay this model to the peer. The manager / signal server returns the frame
    /// wrapped in an `AuthorizedRequestRemote` (a trusted capability-ceiling
    /// stamp); with no authorizer the plain frame is relayed unchanged.
    Forward(SignalingModel),
    /// Reject the request (default-deny: neither an owner/org authorization nor a
    /// valid grant for the target). An error response is returned to the sender.
    Reject {
        code: DeskErrorCode,
        message: String,
    },
}

/// Stamps a trusted capability ceiling onto every `RequestRemoteAccess` before it is
/// relayed to the host — the enforcement seam that lets the host drop any bare
/// `RequestRemoteAccess` from any upstream (defense against a grant
/// session stripping its stamp to masquerade as an owner). The manager and the
/// signal server each implement it (rule 22, same shape): an owner / org
/// authorization stamps `access_ceiling: None` (full), a valid redeemed grant
/// stamps `Some(ceiling)`, and neither is a default-deny reject. The signal
/// server injects its own single-account/grant implementation; a handler with no
/// authorizer relays plainly (used where the host applies no central trust).
pub trait RequestRemoteAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        actor: &'a ConnectionState,
        connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = RequestRemoteOutcome> + Send + 'a>>;
}

// ====== TerminalStartAuthorizer (StartTerminal capability-ceiling stamp) ======

/// Stamps a trusted capability ceiling onto a `StartTerminal` frame before it is
/// relayed to the host — the terminal analogue of [`RequestRemoteAuthorizer`]. The
/// remote terminal opens on a distinct WS connection that never does a
/// `RequestRemoteAccess`, so without this stamp the host has no admission / ceiling for it
/// (and its first door would either reject it or fall back to the host global). The
/// manager and the signal server each implement it (rule 22, same shape): an owner
/// session stamps `access_ceiling: None` (full control), a valid redeemed grant
/// stamps `Some(ceiling)`, and anything else is a default-deny reject. Reuses
/// [`RequestRemoteOutcome`]: `Forward` carries the frame wrapped in an
/// `AuthorizedTerminalStart`, `Reject` fails the terminal open. Unlike
/// `RequestRemoteAuthorizer` this is invoked directly by the terminal WS controller
/// (which builds the `StartTerminal` frame itself) rather than through the signaling
/// handler's per-type dispatch.
pub trait TerminalStartAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        actor: &'a ConnectionState,
        connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = RequestRemoteOutcome> + Send + 'a>>;
}

// ====== OwnerPlaneAuthorizer (owner-plane management-frame gate) ======

/// Outcome of authorizing an owner-plane management frame before it is relayed to
/// the host.
pub enum OwnerPlaneOutcome {
    /// The actor is the device owner (or org-authorized); relay the frame.
    Allow,
    /// The actor is not the owner (e.g. a capped grant-holder); default-deny. An
    /// error response is returned to the sender.
    Reject {
        code: DeskErrorCode,
        message: String,
    },
}

/// Default-denies owner-plane device-management frames
/// (`GetSystemInfo` / `SystemInfoRetrieved` / `ChangeDisplaySettings`) for
/// any sender that is not the
/// target device's owner (or an org-authorized operator). These frames carry no
/// capability ceiling and are meaningful only to the owner, so a capped
/// grant-holder session must never reach them.
///
/// `Some` only in the manager, where the owner/grant distinction is computed
/// per-target (a `CookieAuth` browser is not intrinsically owner or grant — it
/// depends on the target device). The signal server leaves it unset: there the
/// same frames are already denied for code sessions inside `forward_to_peer`
/// (`is_owner_plane_management_frame`), and an owner drives its own device by
/// cookie session, so no central owner-plane gate is needed (rule 22 keeps both
/// control-end flows identical).
pub trait OwnerPlaneAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        actor: &'a ConnectionState,
        connection_map: &'a SharedConnectionMap,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = OwnerPlaneOutcome> + Send + 'a>>;
}

// ====== AuditObserver trait ======

/// Consumes inbound `AiAuditEvent` frames for persistence. The manager
/// implements this to write the audit row (after re-deriving the trusted
/// subject from the reporting connection's `AuthContext` and applying the
/// persist-level filter); the signal server leaves it unset, so audit frames
/// are simply ignored there. `source` is the reporting connection (a
/// token-authenticated desk server).
pub trait AuditObserver: Send + Sync {
    fn on_audit_event<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== EdgeExecObserver trait ======

/// Consumes inbound `EdgeExecResult` frames (a structured
/// `EdgeExecDisposition` for one central-agent execution attempt) from
/// a desk-server daemon. Manager and OSS Signal route the result into their
/// respective durable task stores, keyed by the per-attempt `request_id` and
/// validated against the connection that received the matching
/// `EdgeExecRequest`. `source` is the reporting connection (a
/// token-authenticated desk server).
pub trait EdgeExecObserver: Send + Sync {
    fn on_edge_exec_result<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== Opaque binary signaling observer ======

/// Consumes a bounded binary frame received on a normal signaling connection.
/// The generic signaling facade never interprets or logs its payload. Central
/// implementations use this only for the volatile exec-PTY carrier relay; text
/// signaling and durable routing remain separate.
pub trait BinaryFrameObserver: Send + Sync {
    fn on_binary_frame<'a>(
        &'a self,
        source: &'a ConnectionState,
        frame: bytes::Bytes,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), DeskSignalFacadeError>> + Send + 'a>,
    >;
}

// ====== ExecStateReplyObserver trait ======

/// Consumes inbound `ExecStateReply` frames that answer a query the central brain
/// itself issued (a reconcile of an execution whose live result it lost).
/// Manager and OSS Signal feed the reply into a state-query pending store keyed
/// by execution generation and validated against the reporting connection. A
/// reply carrying a `to_connection_id` is a browser-initiated query's answer and
/// is relayed to that peer instead.
pub trait ExecStateReplyObserver: Send + Sync {
    fn on_exec_state_reply<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== RemoteToolObserver trait ======

/// Consumes inbound `RemoteToolResponse` frames (chunks of an already-redacted
/// remote read result, or a wholesale error) from a desk-server daemon. The
/// manager implements this to feed the chunk into its remote-tool pending store,
/// keyed by `request_id` and validated against the connection the matching
/// `RemoteToolRequest` was written to; the signal server leaves it unset, so the
/// frames are ignored there. `source` is the reporting connection (a
/// token-authenticated desk server).
pub trait RemoteToolObserver: Send + Sync {
    fn on_remote_tool_response<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== ComputerActionObserver trait ======

/// Consumes centrally-owned Computer Use lifecycle frames. The observer binds
/// each frame to the authenticated reporting connection and the exact pending
/// execution generation before resolving a mutation waiter.
pub trait ComputerActionObserver: Send + Sync {
    fn on_computer_action_lifecycle<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== ComputerUseReadinessObserver trait ======

/// Consumes bounded dynamic Computer Use readiness from an authenticated host.
/// Implementations derive device/connection ownership from `source`; payload
/// fields never self-assert a manager node or presence owner.
pub trait ComputerUseReadinessObserver: Send + Sync {
    fn on_computer_use_readiness<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== DesktopObservationObserver trait ======

/// Consumes host-internal desktop observation verification responses and active
/// revocation notifications from an authenticated device connection. Never
/// relayed to browsers or other peers.
pub trait DesktopObservationObserver: Send + Sync {
    fn on_desktop_observation_verified<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    fn on_desktop_observation_state_changed<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    fn on_desktop_actions_interrupted<'a>(
        &'a self,
        _source: &'a ConnectionState,
        _model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    fn on_collaboration_annotation_displayed<'a>(
        &'a self,
        _source: &'a ConnectionState,
        _model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

// ====== ForwardLifecycleObserver trait ======

/// Observes a signaling frame only after it has been delivered to its target.
/// Manager uses this narrow, wire-neutral seam for its best-effort user activity
/// timeline; OSS Signal leaves it unset. Implementations must not fail or delay
/// the primary forwarding result.
pub trait ForwardLifecycleObserver: Send + Sync {
    fn on_delivered<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== SupportCodeMinter trait ======

/// Central-brain lifecycle for temporary support codes: mint on an inbound
/// `RequestSupportCode`, revoke on an inbound `RevokeSupportCode`.
///
/// Only a central brain (the manager) implements this. On mint it resolves
/// `source`'s owner-bound device, stores a short-lived code in shared state and
/// writes the issued code onto `source`'s own session as `SupportCodeIssued`. On
/// revoke it verifies `source` owns the code's device, then drops the code so it
/// can no longer be redeemed. A plain signal server leaves this unset, so both
/// frames are ignored there (support codes are a manager feature). `source` is the
/// requesting connection — a token-authenticated desk server whose regular
/// `Server` upstream carries the frame (there is no dedicated support upstream).
pub trait SupportCodeMinter: Send + Sync {
    fn on_request_support_code<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    fn on_revoke_support_code<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

/// Frames that may create, extend, or exercise remote access. The central lock
/// gate resolves the target host and rejects these while its durable mirror is
/// locked. Cleanup, heartbeat, and host→central lock maintenance remain allowed.
pub(crate) fn remote_access_frame_requires_unlocked(t: SignalingType) -> bool {
    !matches!(
        t,
        SignalingType::SendHeartbeat
            | SignalingType::HeartbeatAcknowledged
            | SignalingType::FetchConnections
            | SignalingType::ConnectionsFetched
            | SignalingType::ConnectionRemoved
            | SignalingType::ReleaseControl
            | SignalingType::ControlReleased
            | SignalingType::CloseRemoteSession
            | SignalingType::CloseTerminal
            | SignalingType::RequestSupportCode
            | SignalingType::SupportCodeIssued
            | SignalingType::RevokeSupportCode
            | SignalingType::RevokeAccessGrant
            | SignalingType::UpdateRemoteAccessLock
            | SignalingType::RemoteAccessLockUpdated
            | SignalingType::TerminateRemotePeer
            | SignalingType::RemotePeerTerminationResolved
            | SignalingType::SystemInfoRetrieved
            | SignalingType::DisplaySettingsChanged
            | SignalingType::PrivateScreenVisibilitySet
            | SignalingType::MediaPipelineRetryCompleted
            | SignalingType::FilesListed
            | SignalingType::FileDeleted
            | SignalingType::DirectoryCreated
            | SignalingType::TerminalCommandsListed
            | SignalingType::ReportAiAuditEvent
            | SignalingType::EdgeExecutionCompleted
            | SignalingType::ExecutionStateReported
            | SignalingType::RemoteToolOutputUpdated
            | SignalingType::DesktopObservationVerified
            | SignalingType::DesktopObservationStateChanged
            | SignalingType::DesktopActionsInterrupted
            | SignalingType::CollaborationAnnotationDisplayed
            | SignalingType::SyncCommandTemplates
            | SignalingType::SyncCommandBlocklist
            | SignalingType::Error
            | SignalingType::Unknown
    )
}

// ====== Host remote-access lock traits ======

pub enum RemoteAccessAdmissionOutcome {
    Allow,
    Reject {
        code: DeskErrorCode,
        message: String,
    },
}

/// Central durable-lock gate evaluated before any control-end request can reach
/// a host or central orchestration path. Both OSS signal and manager install it.
pub trait RemoteAccessAdmissionAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        source: &'a ConnectionState,
        connections: &'a SharedConnectionMap,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = RemoteAccessAdmissionOutcome> + Send + 'a>,
    >;
}

/// Consumes authenticated host requests that update the durable central lock
/// mirror or terminate one remote peer, then writes the matching ack to `source`.
pub trait HostRemoteAccessController: Send + Sync {
    fn on_lock_request<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    fn on_terminate_peer_request<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}

// ====== FetchConnectionsResolver trait ======

/// Resolves a `FetchConnections` request into the connection list to return.
///
/// Both hosts install a resolver before reading frames. OSS filters its local
/// map by owner or live grant; Manager intersects shared presence with current
/// database permissions. An unset resolver denies enumeration.
///
/// `requester` is the asking connection (carries the trusted `AuthContext` used
/// for scoped authorization); `scope` is the parsed request payload.
pub trait FetchConnectionsResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        requester: &'a ConnectionState,
        scope: FetchConnectionsScope,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<ConnectionModel>, DeskSignalFacadeError>>
                + Send
                + 'a,
        >,
    >;
}

// ====== PeerFrameRelay trait ======

/// Result of a cross-instance peer-frame relay attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayOutcome {
    /// The frame was delivered to the peer connection on its owning instance.
    Delivered,
    /// No instance currently holds the target connection (genuinely offline).
    NotFound,
}

/// Relays a signaling frame whose `to_connection_id` this instance does not hold
/// locally, by forwarding it to the instance that does.
///
/// The signal server leaves this unset — it is single-instance, so a local miss is
/// a genuine "connection not found". The manager implements it: it resolves the
/// target connection to its owning instance via the connection-location registry
/// and forwards the frame over an authenticated internal hop, where the owning
/// instance delivers it to the local peer ([`deliver_to_local_peer`]). Both relay
/// directions flow through this — browser→host (OFFER / ICE) and host→browser
/// (ANSWER / ICE) — because each frame is routed independently by its
/// `to_connection_id`, and a browser connection (absent from device presence) is
/// locatable here just like a host.
///
/// The returned future is intentionally **not** `Send`: the whole signaling stack
/// runs on the single-threaded actix runtime (`rt::spawn`) on both the manager and
/// the OSS signal server, and the manager's implementation drives the internal hop
/// with `awc` (which is `!Send`). The trait object itself is `Send + Sync` so it can
/// live in the shared handler.
pub trait PeerFrameRelay: Send + Sync {
    fn relay<'a>(
        &'a self,
        to_connection_id: &'a str,
        from_connection_id: &'a str,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<RelayOutcome, DeskSignalFacadeError>> + 'a>,
    >;
}

/// Receives private owner backup responses, bound to the reporting host connection.
pub trait FileRecoveryObserver: Send + Sync {
    fn on_file_recovery_reply<'a>(
        &'a self,
        source: &'a ConnectionState,
        model: &'a SignalingModel,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
}
