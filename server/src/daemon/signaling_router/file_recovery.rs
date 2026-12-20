use super::*;
use crate::daemon::reply_routes::Duplicate;
use desk_agent_protocol::file_recovery::{
    FileRecoveryFailure, FileRecoveryOutcome, FileRecoveryReply, FileRecoveryRequest,
    MANAGEMENT_GRANT,
};

pub(super) async fn handle(ctx: &RouterContext, model: &SignalingModel) -> Result<(), RouterError> {
    // This is a user management operation, not an AI action. It remains available
    // when AI Agent is disabled so owners can retrieve/clean old backups.
    let reject = |reason| reply_failure(ctx, model, reason);
    let Some(authz) = ctx.inbound_authz.as_ref() else {
        reject(FileRecoveryFailure::Unauthorized);
        return Ok(());
    };
    let Some(actor) = authz.actor.user_id.filter(|id| *id > 0) else {
        reject(FileRecoveryFailure::Unauthorized);
        return Ok(());
    };
    if !authz
        .orchestrator_grants
        .iter()
        .any(|grant| grant == MANAGEMENT_GRANT)
    {
        reject(FileRecoveryFailure::Unauthorized);
        return Ok(());
    }
    let Some(authority) = ctx.file_recovery_authority.as_ref() else {
        reject(FileRecoveryFailure::IdentityChanged);
        return Ok(());
    };
    let decoded = if model.signaling_type == SignalingType::ManageFileRecovery {
        model.get_data::<FileRecoveryRequest>()
    } else {
        model
            .get_data::<desk_agent_protocol::file_recovery::SnapshotProbe>()
            .map(Into::into)
    };
    let request = match decoded {
        Ok(request)
            if request.command.validate().is_ok()
                && desk_signal_facade::service::file_recovery::request_type(&request.command)
                    == model.signaling_type =>
        {
            request
        }
        _ => {
            reject(FileRecoveryFailure::InvalidRequest);
            return Ok(());
        }
    };
    // The reply carries backup records and file text owed to this connection's
    // central alone; the worker's answer is routed back to it.
    let Some(connection) = ctx.connection_tx.as_ref() else {
        log::warn!("[router] dropping a recovery request outside a connection");
        return Ok(());
    };
    let worker_lost = failure_text(ctx, model, FileRecoveryFailure::WorkerUnavailable);
    let dispatch_id = match ctx.worker_mgr.reply_routes().register(
        &model.request_id,
        connection,
        desk_signal_facade::service::file_recovery::reply_type(model.signaling_type),
        worker_lost,
    ) {
        Ok(dispatch_id) => dispatch_id,
        // A repeated frame: the request it repeats still answers.
        Err(Duplicate::SameConnection) => return Ok(()),
        Err(Duplicate::OtherConnection) => {
            reject(FileRecoveryFailure::InvalidRequest);
            return Ok(());
        }
    };
    let payload = desk_ipc_protocol::message::FileRecoveryRequestPayload {
        request_id: dispatch_id.clone(),
        connection_id: None,
        authority: authority.clone(),
        actor_id: actor.to_string(),
        device_id: authz.audience.clone(),
        request,
    };
    if ctx
        .worker_mgr
        .send_file_recovery_request(payload)
        .await
        .is_err()
    {
        ctx.worker_mgr.reply_routes().take(&dispatch_id);
        reject(FileRecoveryFailure::WorkerUnavailable);
    }
    Ok(())
}

/// Answer the request with `reason` on the connection it arrived on.
pub(super) fn reply_failure(
    ctx: &RouterContext,
    model: &SignalingModel,
    reason: FileRecoveryFailure,
) {
    ctx.reply_to_requester(failure_text(ctx, model, reason));
}

fn failure_text(
    ctx: &RouterContext,
    model: &SignalingModel,
    reason: FileRecoveryFailure,
) -> String {
    let reply = FileRecoveryReply {
        authority: ctx
            .file_recovery_authority
            .clone()
            .unwrap_or_else(|| "0".repeat(64)),
        os_user: String::new(),
        outcome: FileRecoveryOutcome::Unavailable { reason },
    };
    let frame = SignalingModel::success_response(
        &model.request_id,
        desk_signal_facade::service::file_recovery::reply_type(model.signaling_type),
        None,
        None,
        Some(&reply),
    )
    .expect("a recovery reply is plain data");
    serde_json::to_string(&frame).expect("a recovery reply is plain data")
}
