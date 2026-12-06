//! Which output of a resident session worker may leave the daemon. Resident
//! workers of different sessions run as different users, so a reply is
//! admitted only from the worker its request or connection belongs to. The
//! same rules apply to Linux and Windows resident workers.
use super::resident_global_control;
use crate::daemon::exec_capacity::ExecCapacity;
use crate::daemon::reply_routes::ReplyRoutes;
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
    requests: &ResidentRequestRoutes,
    reply_routes: &ReplyRoutes,
) -> bool {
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
        // An error reply to a connection-less request names no connection.
        // (A worker answers a physical-mode restore with `PhysicalDisplayMode`,
        // never with an error, so this does not consume that route.)
        WorkerToService::SignalingError(payload) if payload.connection_id.is_empty() => requests
            .admit_reply(
                &payload.request_id,
                key,
                incarnation,
                payload.signaling_type,
            ),
        _ => match message.connection_id() {
            Some(connection_id) => owns_connection(connection_id),
            None => connection_less_reply_admitted(
                message,
                key,
                incarnation,
                exec_capacity,
                requests,
                reply_routes,
            ),
        },
    }
}

fn connection_less_reply_admitted(
    message: &WorkerToService,
    key: &WorkerKey,
    incarnation: WorkerIncarnation,
    exec_capacity: &ExecCapacity,
    requests: &ResidentRequestRoutes,
    reply_routes: &ReplyRoutes,
) -> bool {
    match message {
        WorkerToService::ExecSpawnReport(payload) => {
            central_execution_of(exec_capacity, &payload.request_id, key, incarnation)
        }
        WorkerToService::ExecHeartbeat(payload) => {
            central_execution_of(exec_capacity, &payload.request_id, key, incarnation)
        }
        WorkerToService::ExecutionCompleted(payload) => {
            central_execution_of(exec_capacity, &payload.request_id, key, incarnation)
        }
        WorkerToService::ExecOutputRead(payload) => central_execution_of(
            exec_capacity,
            &payload.execution_generation,
            key,
            incarnation,
        ),
        // Answered under the dispatch id, from the worker instance that took
        // the dispatch; the route stays until that answer or the worker's end.
        WorkerToService::FileRecoveryManaged(payload) => {
            reply_routes.is_bound_to(&payload.request_id, key, incarnation)
        }
        WorkerToService::TerminalCommandsListed(payload) => requests.admit_reply(
            &payload.request_id,
            key,
            incarnation,
            SignalingType::TerminalCommandsListed,
        ),
        WorkerToService::RemoteReadCompleted(payload) => {
            reply_routes.is_bound_to(&payload.request_id, key, incarnation)
        }
        WorkerToService::ComputerActionStarted(payload) => requests.admit_reply(
            &payload.request_id,
            key,
            incarnation,
            SignalingType::ComputerActionStarted,
        ),
        WorkerToService::ComputerActionCompleted(payload) => requests.admit_reply(
            &payload.request_id,
            key,
            incarnation,
            SignalingType::ComputerActionCompleted,
        ),
        // A stop request's answer, under the stop request's own id.
        WorkerToService::ComputerActionStateReported(payload) => requests.admit_reply(
            &payload.request_id,
            key,
            incarnation,
            SignalingType::ComputerActionStateReported,
        ),
        _ => false,
    }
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
