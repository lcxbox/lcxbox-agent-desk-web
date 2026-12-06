//! Worker replies owed to the one central connection that asked.
//!
//! Recovery management and central reads return device data (backup records,
//! exported file text, redacted read output). The worker answers under the
//! daemon's dispatch id; the reply goes back under the central's own id, only
//! on the connection the request arrived on. A reply whose connection has
//! ended, or whose dispatch is no longer pending, is dropped rather than
//! broadcast to the other upstreams.
use super::*;
use crate::daemon::worker_manager::RetiredWorker;
use desk_ipc_protocol::message::{
    FileRecoveryReplyPayload, RemoteReadCompletedPayload, RemoteReadResult,
};

pub(super) fn relay_file_recovery_managed(
    router_ctx: &RouterContext,
    payload: FileRecoveryReplyPayload,
) {
    let Some(route) = router_ctx
        .worker_mgr
        .reply_routes()
        .take(&payload.request_id)
    else {
        debug!("[SignalingProxy] dropping a recovery reply nobody waits for");
        return;
    };
    if let Some(text) = typed_signaling_text(
        &route.request_id,
        SignalingType::FileRecoveryManaged,
        payload.connection_id,
        &payload.reply,
    ) && route.connection.send(text).is_err()
    {
        debug!(
            "[SignalingProxy] dropping a recovery reply for an ended connection: request_id={}",
            route.request_id
        );
    }
}

pub(super) fn relay_remote_read_completed(
    router_ctx: &RouterContext,
    payload: RemoteReadCompletedPayload,
) {
    let Some(route) = router_ctx
        .worker_mgr
        .reply_routes()
        .take(&payload.request_id)
    else {
        debug!("[SignalingProxy] dropping a read result nobody waits for");
        return;
    };
    let result = match payload.result {
        RemoteReadResult::Output(bytes) => Ok(bytes),
        RemoteReadResult::Error(error) => Err(error),
    };
    signaling_router::send_remote_read_result(&route.connection, &route.request_id, result);
}

/// End the dispatches a departed worker instance never answered, telling each
/// requester whose connection is still up that the worker is gone.
pub(super) fn end_for_retired_worker(router_ctx: &RouterContext, retired: &RetiredWorker) {
    for route in router_ctx
        .worker_mgr
        .reply_routes()
        .take_bound_to(retired.worker_key.as_ref(), retired.incarnation)
    {
        let _ = route.connection.send(route.worker_lost);
    }
}

#[cfg(test)]
#[path = "requester_replies_tests.rs"]
mod tests;
