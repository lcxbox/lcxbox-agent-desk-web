//! Worker replies owed to the one central connection that asked.
//!
//! File recovery, remote reads, Computer Actions and terminal lists return to
//! the requesting socket. The worker reply is admitted against its dispatch
//! and worker incarnation before these helpers restore the requester's ID.
use super::*;
use crate::daemon::reply_routes::Route;
use crate::daemon::worker_manager::RetiredWorker;
use desk_ipc_protocol::message::{
    ComputerActionPayloadStagedIpc, FileRecoveryReplyPayload, RemoteReadCompletedPayload,
    RemoteReadResult,
};

pub(super) fn relay_file_recovery_managed(route: Option<Route>, payload: FileRecoveryReplyPayload) {
    let Some(route) = route else {
        debug!("[SignalingProxy] dropping a recovery reply nobody waits for");
        return;
    };
    let kind =
        desk_signal_facade::service::file_recovery::worker_reply_type(payload.snapshot_phase);
    let body = if let desk_agent_protocol::file_recovery::FileRecoveryOutcome::InputSnapshot {
        operation_id,
        status,
    } = payload.reply.outcome
    {
        typed_signaling_text(
            &route.request_id,
            kind,
            payload.connection_id,
            &desk_agent_protocol::file_recovery::SnapshotReport {
                authority: payload.reply.authority,
                os_user: payload.reply.os_user,
                operation_id,
                status,
            },
        )
    } else {
        typed_signaling_text(
            &route.request_id,
            kind,
            payload.connection_id,
            &payload.reply,
        )
    };
    if let Some(text) = body
        && route.connection.send(text).is_err()
    {
        debug!(
            "[SignalingProxy] dropping a recovery reply for an ended connection: request_id={}",
            route.request_id
        );
    }
}

pub(super) fn relay_remote_read_completed(
    route: Option<Route>,
    payload: RemoteReadCompletedPayload,
) {
    let Some(route) = route else {
        debug!("[SignalingProxy] dropping a read result nobody waits for");
        return;
    };
    let result = match payload.result {
        RemoteReadResult::Output(bytes) => Ok(bytes),
        RemoteReadResult::Error(error) => Err(error),
    };
    signaling_router::send_remote_read_result(&route.connection, &route.request_id, result);
}

/// Select the socket before building a central reply so its original request ID
/// is restored. Browser replies follow their owning upstream across reconnects.
pub(super) fn relay_reply(
    ctx: &RouterContext,
    id: &str,
    route: Option<Route>,
    connection: Option<&str>,
    frame: impl FnOnce(&str) -> Option<String>,
) {
    if let Some(browser) = connection {
        if let Some(text) = frame(id) {
            ctx.upstreams.to_browser(browser, text);
        }
    } else if let Some(route) = route
        && let Some(text) = frame(&route.request_id)
    {
        let _ = route.connection.send(text);
    }
}

pub(super) fn relay_computer<T: serde::Serialize>(
    ctx: &RouterContext,
    route: Option<Route>,
    id: &str,
    kind: SignalingType,
    browser: Option<String>,
    body: &T,
) {
    relay_reply(ctx, id, route, browser.as_deref(), |original| {
        typed_signaling_text(original, kind, browser.clone(), body)
    });
}

pub(super) fn relay_computer_action_payload_staged(
    route: Option<Route>,
    payload: ComputerActionPayloadStagedIpc,
) {
    let Some(route) = route else {
        debug!("[SignalingProxy] dropping a staged payload reply nobody waits for");
        return;
    };
    let text = if let Some(message) = payload.error_message {
        SignalingModel::error(
            &route.request_id,
            SignalingType::ComputerActionPayloadStaged,
            None,
            payload.connection_id,
            desk_utils::error::DeskErrorCode::INVALID_PARAMS,
            &message,
        )
        .ok()
        .and_then(|frame| serde_json::to_string(&frame).ok())
    } else if let Some(staged) = payload.staged {
        typed_signaling_text(
            &route.request_id,
            SignalingType::ComputerActionPayloadStaged,
            payload.connection_id,
            &staged,
        )
    } else {
        None
    };
    if let Some(text) = text {
        let _ = route.connection.send(text);
    }
}

/// End the dispatches a departed worker instance never answered, telling each
/// requester whose connection is still up that the worker is gone.
pub(super) fn end_for_retired_worker(router_ctx: &RouterContext, retired: &RetiredWorker) {
    router_ctx
        .worker_mgr
        .reply_routes()
        .end_worker(retired.worker_key.as_ref(), retired.incarnation);
}

#[cfg(test)]
#[path = "requester_replies_tests.rs"]
mod tests;
