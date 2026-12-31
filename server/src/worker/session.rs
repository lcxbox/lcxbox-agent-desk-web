use crate::worker::agent::LocalDeviceAgent;
use crate::{
    host_control::{HostControlHub, UpstreamForwarder, upstream::spawn_upstream_ws_task},
    model::policy_access::PolicyAccess,
    model::settings::{Args, Settings, SharedSettings, StartupMode},
    service::signaling::{DeskSession, DeskSessionMessage, DeskSessionSender},
    worker::{
        clipboard_dispatcher::ClipboardDispatcher,
        desktop_monitor,
        file_transfer_dispatcher::FileTransferDispatcher,
        input_dispatcher::InputDispatcher,
        media_producer::{MediaProducer, StartMediaResult},
        physical_display,
        policy_mirror::PolicyMirror,
        shared_capture::CaptureKey,
        virtual_display::{
            RestartStep, VirtualDisplayState, resolve_attach_with_backoff, run_set_mode,
        },
        whiteboard_dispatcher::WhiteboardDispatcher,
    },
};
use actix_web::web;
use desk_agent_protocol::AgentOutcome;
use desk_agent_protocol::browser_control::BrowserAction;
use desk_agent_protocol::computer_use::{
    ComputerActionCompleted, ComputerActionKind, ComputerActionOutput, ComputerActionPhase,
    ComputerActionResultClass, ComputerActionStartDisposition, ComputerActionStarted,
    ComputerActionStateReport, ComputerActionStepFact, FilePatchAction,
};
use desk_input_injection::display_watcher;
use desk_ipc_protocol::{
    dual_transport::{EventReceiver, EventSender, MediaSender, framed, inprocess},
    message::{
        AgentResponsePayload, ComputerActionCompletedPayload, ComputerActionStartedPayload,
        ComputerActionStateReportedPayload, ComputerUseReadinessPayload, DesktopChangedPayload,
        ExecCancelPayload, ExecHeartbeatPayload, ExecResultIpcPayload, ExecSpawnReportPayload,
        FileTransferPayload, FilesListedPayload, HeartbeatPayload, InteractiveRouteAppliedPayload,
        LocaleAppliedPayload, ManagerResponseRefPayload, PrivateScreenStateChangedPayload,
        RemoteAccessStateAppliedPayload, SecurityPolicyAppliedPayload, ServiceToWorker,
        SignalingErrorPayload, StopMediaPayload, SystemInfoRetrievedPayload, TerminalClosedPayload,
        TerminalCommandsListedPayload, TerminalOutputProducedPayload, TerminalStartedPayload,
        VirtualDisplayAttachOutcome, VirtualDisplayAttachResultPayload, WorkerInitPayload,
        WorkerProfile, WorkerToService,
    },
    transport::{read_message, write_message},
};
use desk_server_user::model::CurrentUser;
use desk_signal_facade::model::files::FileListResponse;
use desk_signal_facade::model::policy_snapshot::PolicySnapshot;
use desk_signal_facade::model::private_screen::{
    PrivateScreenStateChangedData, SetPrivateScreenVisibilityData,
};
use desk_signal_facade::model::signal::PeerSignalingSender;
use desk_signal_facade::model::signal::{SignalingModel, SignalingType};
use desk_signal_facade::model::system_info::SystemInfo;
use desk_signal_facade::model::terminal::{TerminalList, TerminalOutputData};
#[cfg(target_os = "linux")]
use desk_utils::linux_display::{LinuxDisplayServer, detect_linux_display_environment};
use desk_virtual_display::VirtualDisplayController;

/// Whether a daemon command still applies while remote access is locked.
///
/// A locked host refuses remote work, but not the instructions that describe
/// the host itself. The locale is already persisted by the time it arrives, so
/// dropping it would leave the worker rendering in a language the host has
/// stopped using — permanently, because nothing re-sends it on unlock.
///
/// The security policy is absent from this decision on purpose: it is applied
/// on the transport reader task, ahead of the loop this guards, so an operator
/// revoking a capability during a lock is never subject to it.
pub(crate) fn survives_remote_access_lock(msg: &ServiceToWorker) -> bool {
    matches!(
        msg,
        ServiceToWorker::Shutdown
            | ServiceToWorker::Init(_)
            | ServiceToWorker::SetRemoteAccessState(_)
            | ServiceToWorker::SetInteractiveRoute(_)
            | ServiceToWorker::SetLocale(_)
            | ServiceToWorker::SetAgentSessionUploadDir(_)
            | ServiceToWorker::SetExecSandboxLabelIdle(_)
            | ServiceToWorker::DetachVirtualDisplay
            | ServiceToWorker::InterruptDesktopActions { .. }
            | ServiceToWorker::RevokeExecSandboxLabels(_)
            | ServiceToWorker::ManageLocalFileRecovery(_)
    ) || matches!(
        msg,
        ServiceToWorker::SetVirtualDisplayExclusive(payload) if !payload.desired
    ) || matches!(
        msg,
        ServiceToWorker::SetPhysicalDisplayMode(payload)
            if matches!(
                payload.action,
                desk_ipc_protocol::message::PhysicalDisplayAction::Restore { .. }
            )
    )
}

/// Answers a file write dropped by the remote-access lock. Controllers wait
/// for these requests without a fixed timeout, so a silent drop would leave
/// them waiting for as long as the connection stays open.
pub(crate) async fn reject_locked_file_write(
    session: &mut crate::service::signaling::DeskSession,
    msg: &ServiceToWorker,
) {
    let (request_id, connection_id, response_type) = match msg {
        ServiceToWorker::DeleteFile(payload) => (
            &payload.request_id,
            &payload.connection_id,
            desk_signal_facade::model::signal::SignalingType::FileDeleted,
        ),
        ServiceToWorker::CreateDirectory(payload) => (
            &payload.request_id,
            &payload.connection_id,
            desk_signal_facade::model::signal::SignalingType::DirectoryCreated,
        ),
        _ => return,
    };
    let _ = session
        .session
        .send_error(
            request_id,
            response_type,
            Some(connection_id.clone()),
            desk_utils::error::DeskErrorCode::REMOTE_ACCESS_LOCKED,
            "Remote access is locked",
        )
        .await;
}

/// How often a running command reports that it is still running.
///
/// Long enough that many busy hosts do not flood the link, short enough
/// that an operator watching a long command sees it move. Losing a beat costs
/// nothing: the authoritative answer is a state query against the ledger.
const EXEC_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
use log::{error, info, warn};
use std::collections::HashSet;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
};

mod computer_action;
mod connection;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod file_recovery;
mod file_recovery_quota;
#[cfg(test)]
pub(crate) fn locked_worker_reply(message: &ServiceToWorker) -> WorkerToService {
    assert!(runtime::remote_access_blocks(
        &AtomicBool::new(true),
        message
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    runtime::reject_locked_central_request(&tx, message, &mut Default::default());
    let result = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    result
}

#[cfg(test)]
mod lock_matrix_tests {
    use super::*;
    use desk_ipc_protocol::local_file_recovery::{
        LocalFileRecoveryCommand, LocalFileRecoveryRequest,
    };
    use desk_ipc_protocol::message::{
        PhysicalDisplayAction, RevokeExecSandboxLabelsRequest, SetPhysicalDisplayModePayload,
        SetVirtualDisplayExclusivePayload,
    };

    #[test]
    fn survives_remote_access_lock_matches_recovery_matrix() {
        assert!(survives_remote_access_lock(
            &ServiceToWorker::SetVirtualDisplayExclusive(SetVirtualDisplayExclusivePayload {
                op_id: 1,
                desired: false,
                prompt_duration_ms: 0,
            })
        ));
        assert!(!survives_remote_access_lock(
            &ServiceToWorker::SetVirtualDisplayExclusive(SetVirtualDisplayExclusivePayload {
                op_id: 2,
                desired: true,
                prompt_duration_ms: 0,
            })
        ));
        assert!(survives_remote_access_lock(
            &ServiceToWorker::DetachVirtualDisplay
        ));
        assert!(survives_remote_access_lock(
            &ServiceToWorker::SetPhysicalDisplayMode(SetPhysicalDisplayModePayload {
                request_id: "r1".into(),
                connection_id: "c1".into(),
                connection_epoch: "e1".into(),
                device_name: "DISPLAY1".into(),
                capture_backend: "gdi".into(),
                operation_id: 1,
                action: PhysicalDisplayAction::Restore {
                    original_selector: "1920x1080@60".into(),
                    expected_applied_selector: "1280x720@60".into(),
                    expected_display_identity: "id-1".into(),
                },
            })
        ));
        assert!(!survives_remote_access_lock(
            &ServiceToWorker::SetPhysicalDisplayMode(SetPhysicalDisplayModePayload {
                request_id: "r2".into(),
                connection_id: "c1".into(),
                connection_epoch: "e1".into(),
                device_name: "DISPLAY1".into(),
                capture_backend: "gdi".into(),
                operation_id: 2,
                action: PhysicalDisplayAction::Select {
                    selector: "1280x720@60".into(),
                },
            })
        ));
        assert!(survives_remote_access_lock(
            &ServiceToWorker::RevokeExecSandboxLabels(RevokeExecSandboxLabelsRequest {
                request_id: "rev-1".into(),
                os_user: "u1".into(),
            })
        ));
        assert!(survives_remote_access_lock(
            &ServiceToWorker::ManageLocalFileRecovery(LocalFileRecoveryRequest {
                request_id: "loc-1".into(),
                os_user: "u1".into(),
                session_id: 1,
                deadline_unix_ms: 0,
                command: LocalFileRecoveryCommand::Query { after: None },
            })
        ));
    }
}

mod input_window_admission;
#[cfg(test)]
pub(crate) use input_window_admission::tests::lock_parked_plan;
#[cfg(unix)]
mod unix_user_paths;
#[cfg(windows)]
mod windows_user_paths;
pub(crate) use file_recovery_quota::{DeviceWriter, NativeWriter, QuotaClient};
mod initialization;
mod outbound;
mod runtime;
mod tasks;

use outbound::*;
use tasks::*;

#[derive(Debug)]
struct CaptureGeometryReady {
    connection_id: String,
    generation: u64,
    rect: (i32, i32, i32, i32),
}

/// Worker-side session. Stateless wrapper — all mutable state lives in the
/// dispatchers / `DeskSession` instances built per-session inside
/// [`Self::run_with_transports`]. The struct exists so the named-pipe
/// entry point ([`Self::run`]) and the in-process portable entry
/// ([`Self::run_with_transports`]) share an inherent-method namespace.
pub struct WorkerSession;

impl Default for WorkerSession {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerSession {
    pub fn new() -> Self {
        WorkerSession
    }

    pub async fn run(_args: Args, pipe_name: &str) -> Result<(), Box<dyn std::error::Error>> {
        let session = WorkerSession;
        session.connect_and_serve(pipe_name).await
    }
}

#[cfg(test)]
mod tests;
