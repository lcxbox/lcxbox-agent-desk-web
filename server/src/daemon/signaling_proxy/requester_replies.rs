//! Worker replies owed to the one central connection that asked.
//!
//! Recovery management and central reads return device data (backup records,
//! exported file text, redacted read output). They go back only on the
//! connection the request arrived on, found by its `request_id`; a reply whose
//! connection has ended, or that nobody asked for, is dropped rather than
//! broadcast to the other upstreams.
use super::*;
use desk_ipc_protocol::message::{
    FileRecoveryReplyPayload, RemoteReadCompletedPayload, RemoteReadResult,
};

pub(super) fn relay_file_recovery_managed(
    router_ctx: &RouterContext,
    payload: FileRecoveryReplyPayload,
) {
    let Some(connection) = router_ctx.reply_routes.take(&payload.request_id) else {
        debug!(
            "[SignalingProxy] dropping a recovery reply nobody waits for: request_id={}",
            payload.request_id
        );
        return;
    };
    if let Some(text) = typed_signaling_text(
        &payload.request_id,
        SignalingType::FileRecoveryManaged,
        payload.connection_id,
        &payload.reply,
    ) && connection.send(text).is_err()
    {
        debug!(
            "[SignalingProxy] dropping a recovery reply for an ended connection: request_id={}",
            payload.request_id
        );
    }
}

pub(super) fn relay_remote_read_completed(
    router_ctx: &RouterContext,
    payload: RemoteReadCompletedPayload,
) {
    let Some(connection) = router_ctx.reply_routes.take(&payload.request_id) else {
        debug!(
            "[SignalingProxy] dropping a read result nobody waits for: request_id={}",
            payload.request_id
        );
        return;
    };
    let result = match payload.result {
        RemoteReadResult::Output(bytes) => Ok(bytes),
        RemoteReadResult::Error(error) => Err(error),
    };
    signaling_router::send_remote_read_result(&connection, &payload.request_id, result);
}

#[cfg(test)]
#[path = "requester_replies_tests.rs"]
mod tests;
