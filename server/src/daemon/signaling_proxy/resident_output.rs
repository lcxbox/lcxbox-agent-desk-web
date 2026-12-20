//! Which output of a resident session worker may leave the daemon. Resident
//! workers of different sessions run as different users, so a reply is
//! admitted only from the worker its request or connection belongs to. The
//! same rules apply to Linux and Windows resident workers.
use super::resident_global_control;
use crate::daemon::exec_capacity::ExecCapacity;

use crate::daemon::worker_manager::WorkerIncarnation;
use crate::daemon::worker_manager::resident_request_routes::ResidentRequestRoutes;
use desk_ipc_protocol::message::{WorkerKey, WorkerToService};
use desk_signal_facade::model::signal::SignalingType;

///
/// `is_virtual_display_worker` says whether `key` is the worker that owns the
/// virtual display (the console session's Default-desktop worker, see
/// `WorkerManager::is_virtual_display_worker`). Only that worker receives
/// `AttachVirtualDisplay` and `SetVirtualDisplayExclusive`, so only its
/// connection-less answers to them may drive the daemon's supervisor; a worker
/// of another session runs as another user and must not.
#[allow(clippy::too_many_arguments)]
pub(super) fn resident_output_admitted(
    message: &WorkerToService,
    key: &WorkerKey,
    incarnation: WorkerIncarnation,
    owns_connection: impl Fn(&str) -> bool,
    is_virtual_display_worker: bool,
    exec_capacity: &ExecCapacity,
    exec_pending: &super::EdgeExecPending,
    requests: &ResidentRequestRoutes,
) -> bool {
    if let Some(admitted) =
        central_exec_reply_admitted(message, Some(key), incarnation, exec_pending)
    {
        return admitted;
    }
    if resident_global_control(message) {
        return true;
    }
    match message {
        WorkerToService::VirtualDisplayAttachResult(_) | WorkerToService::ExclusiveResult(_) => {
            is_virtual_display_worker
        }
        // Checked afterwards against the stream's bound worker.
        WorkerToService::ExecPtyOpened(_)
        | WorkerToService::ExecPtyOutput(_)
        | WorkerToService::ExecPtyClosed(_) => true,
        // Requests from the worker itself; their handlers verify its identity.
        WorkerToService::FileRecoveryQuotaRequested(_)
        | WorkerToService::StartApplicationHost(_)
        | WorkerToService::LocalFileRecoveryManaged(_) => true,
        // The reply to a connection-less physical-mode restore, from the worker
        // it was sent to. `connection_id()` is `Some("")` for it, so it must be
        // matched here, before the ownership check below.
        WorkerToService::PhysicalDisplayMode(payload) if payload.connection_id.is_empty() => {
            requests.admit_reply(
                &payload.request_id,
                key,
                incarnation,
                SignalingType::DisplaySettingsChanged,
            )
        }
        _ => match message.connection_id() {
            Some(connection_id) => owns_connection(connection_id),
            None => match message {
                WorkerToService::ExecOutputRead(payload) => central_execution_of(
                    exec_capacity,
                    &payload.execution_generation,
                    key,
                    incarnation,
                ),
                _ => false,
            },
        },
    }
}

/// Only the worker instance that received a central command can report its
/// progress or result. Browser executions continue through connection ownership.
pub(super) fn central_exec_reply_admitted(
    message: &WorkerToService,
    key: Option<&WorkerKey>,
    incarnation: WorkerIncarnation,
    pending: &super::EdgeExecPending,
) -> Option<bool> {
    let generation = match message {
        WorkerToService::ExecSpawnReport(payload) => &payload.request_id,
        WorkerToService::ExecHeartbeat(payload) => &payload.request_id,
        WorkerToService::ExecutionCompleted(payload) => &payload.request_id,
        _ => return None,
    };
    let routes = pending.lock().unwrap();
    let route = routes.get(generation);
    if message.connection_id().is_some() {
        return route.is_some().then_some(false);
    }
    Some(
        route
            .and_then(|route| route.worker.as_ref())
            .is_some_and(|worker| {
                worker.worker_key.as_ref() == key && worker.incarnation == incarnation
            }),
    )
}

/// Requester-bound IPC frames cannot be completed by another worker instance.
pub(super) fn requester_reply(message: &WorkerToService) -> Option<(&str, SignalingType, bool)> {
    let (id, kind, error) = match message {
        WorkerToService::FileRecoveryManaged(p) if p.connection_id.is_none() => (
            &p.request_id,
            desk_signal_facade::service::file_recovery::worker_reply_type(p.snapshot_phase),
            false,
        ),
        WorkerToService::RemoteReadCompleted(p) => {
            (&p.request_id, SignalingType::RemoteToolOutputUpdated, false)
        }
        WorkerToService::ComputerActionStarted(p) if p.connection_id.is_none() => {
            (&p.request_id, SignalingType::ComputerActionStarted, false)
        }
        WorkerToService::ComputerActionCompleted(p) if p.connection_id.is_none() => {
            (&p.request_id, SignalingType::ComputerActionCompleted, false)
        }
        WorkerToService::ComputerActionStateReported(p) if p.connection_id.is_none() => (
            &p.request_id,
            SignalingType::ComputerActionStateReported,
            false,
        ),
        WorkerToService::ComputerActionPayloadStaged(p) if p.connection_id.is_none() => (
            &p.request_id,
            SignalingType::ComputerActionPayloadStaged,
            p.error_message.is_some(),
        ),
        WorkerToService::TerminalCommandsListed(p) if p.connection_id.is_none() => {
            (&p.request_id, SignalingType::TerminalCommandsListed, false)
        }
        WorkerToService::SignalingError(p) if p.connection_id.is_empty() => {
            (&p.request_id, p.signaling_type, true)
        }
        _ => return None,
    };
    Some((id, kind, error))
}

/// A central execution dispatched to this worker. A daemon-run root PTY never
/// takes worker output, and a browser-owned execution answers on its
/// connection, so neither admits a connection-less reply.
fn central_execution_of(
    exec_capacity: &ExecCapacity,
    generation: &str,
    key: &WorkerKey,
    incarnation: WorkerIncarnation,
) -> bool {
    exec_capacity.binding(generation).is_some_and(|binding| {
        !binding.daemon_pty
            && binding.owner_connection_id.is_none()
            && binding.target.worker_key.as_ref() == Some(key)
            && binding.target.source_incarnation == incarnation
    })
}

#[cfg(test)]
#[path = "resident_output_tests.rs"]
mod tests;
