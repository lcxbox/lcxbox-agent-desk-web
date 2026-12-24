use super::*;
use crate::daemon::reply_routes::Duplicate;

/// Handle an inbound central read-tool request (§8.3). The daemon gates the one
/// server-stamped capability call against its authoritative settings; the read
/// runs in this process (Default / DeskServer) or in the session user's worker
/// (ServiceDaemon), and its redacted result streams back as a chunked
/// `RemoteToolResponse`. Always replies (a chunk stream or an error frame), so
/// the central's pending entry never hangs; an in-process read replies from its
/// own task and a worker's reply is sent from the worker message loop.
pub(super) async fn handle_remote_tool_request_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use crate::agent_adapter::remote_read::{encode_remote_output, gate_remote_read};
    use desk_agent_protocol::remote_tool::RemoteToolRequest;
    let request: RemoteToolRequest = match model.get_data::<RemoteToolRequest>() {
        Ok(r) => r,
        Err(e) => {
            // No request_id to correlate; log and drop (the manager times out).
            log::warn!("[router] dropping malformed RemoteToolRequest: {e}");
            return Ok(());
        }
    };
    let request_id = request.request_id.clone();
    // Reads return device data owed to this connection's central alone.
    let Some(connection) = ctx.connection_tx.as_ref() else {
        log::warn!("[router] dropping a remote read outside a connection");
        return Ok(());
    };

    if !ctx.settings.read().await.ai_agent.enabled {
        send_remote_tool_error(
            connection,
            &request_id,
            AgentErrorKind::UnsupportedCapability,
            "AI Agent is disabled on this device",
        );
        return Ok(());
    }

    let Some(executor) = ctx.remote_read.clone() else {
        send_remote_tool_error(
            connection,
            &request_id,
            AgentErrorKind::SessionUnavailable,
            "remote read is not available on this host",
        );
        return Ok(());
    };
    if matches!(executor, RemoteReadExecutor::SessionWorker) {
        let policy = ctx.settings.read().await.collection_policy;
        if let Err(error) = gate_remote_read(&request.envelope.clone().into(), &policy) {
            send_remote_tool_error(connection, &request_id, error.kind, &error.message);
            return Ok(());
        }
    }
    let worker_lost = remote_tool_error_text(
        &request_id,
        AgentErrorKind::SessionUnavailable,
        "the session worker running this read exited",
        None,
    );
    let routes = ctx.worker_mgr.reply_routes();
    let dispatch_id = match routes.register(
        &request_id,
        connection,
        SignalingType::RemoteToolOutputUpdated,
        worker_lost,
    ) {
        Ok(dispatch_id) => dispatch_id,
        // A repeated frame: the read it repeats still answers.
        Err(Duplicate::SameConnection) => return Ok(()),
        Err(Duplicate::OtherConnection) => {
            send_remote_tool_error(
                connection,
                &request_id,
                AgentErrorKind::InvalidInput,
                "a read with this request id is already pending",
            );
            return Ok(());
        }
    };

    match executor {
        RemoteReadExecutor::InProcess(invoker) => {
            // A device read can block for as long as the OS holds it (a
            // permission prompt holding an `open()`), so it runs beside the
            // connection loop, which keeps reading and writing meanwhile. A
            // bounded number run at once; the slot is held until the read
            // ends. The result goes back on this connection alone, and is
            // dropped if the connection has ended.
            let Some(slot) = invoker.try_begin_read() else {
                routes.take(&dispatch_id);
                send_remote_tool_error(
                    connection,
                    &request_id,
                    AgentErrorKind::HostAtCapacity,
                    "the device is already running as many reads as it permits",
                );
                return Ok(());
            };
            let worker_mgr = ctx.worker_mgr.clone();
            tokio::spawn(async move {
                let result = invoker
                    .invoke_redacted(request.envelope.into())
                    .await
                    .and_then(|output| encode_remote_output(&output));
                if let Some(route) = worker_mgr.reply_routes().take(&dispatch_id) {
                    send_remote_read_result(&route.connection, &route.request_id, result);
                }
                drop(slot);
            });
        }
        RemoteReadExecutor::SessionWorker => {
            let (ui_ancestors, agent_session_upload_dir) = {
                let settings = ctx.settings.read().await;
                (
                    settings.system.ui_ancestors(),
                    settings.system.agent_session_upload_dir.clone(),
                )
            };
            let read = ServiceToWorker::InvokeRemoteRead(
                desk_ipc_protocol::message::RemoteReadRequestPayload {
                    ui_ancestors,
                    agent_session_upload_dir,
                    request_id: dispatch_id.clone(),
                    envelope: request.envelope,
                },
            );
            if let Err(error) = ctx.worker_mgr.send_to_central_worker(read).await {
                routes.take(&dispatch_id);
                send_remote_tool_error(
                    connection,
                    &request_id,
                    AgentErrorKind::SessionUnavailable,
                    &error,
                );
            }
        }
    }
    Ok(())
}

/// Stream a read's encoded, redacted result to the central as chunks, or its
/// error with the failure class preserved (notably a fail-closed
/// `RedactionFailed` or a gate `PermissionDenied`), so the central loop reports
/// it safely.
pub(crate) fn send_remote_read_result(
    connection: &tokio::sync::mpsc::UnboundedSender<String>,
    request_id: &str,
    result: Result<Vec<u8>, AgentError>,
) {
    use desk_agent_protocol::remote_tool::{REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT, RemoteToolResponse};
    match result {
        Ok(bytes) => {
            for chunk in desk_diagnose_core::chunk::chunk_bytes(
                request_id,
                &bytes,
                REMOTE_TOOL_CHUNK_PAYLOAD_LIMIT,
            ) {
                send_remote_tool_response(connection, &RemoteToolResponse::Chunk(chunk));
            }
        }
        Err(error) => {
            let code = error.error_code.filter(|code| {
                *code == desk_utils::error::DeskErrorCode::AI_DEVICE_UPLOAD_UNAVAILABLE.code()
                    || desk_diagnose_core::device_privacy_prompt::directory_message(Some(*code))
                        .is_some()
            });
            let _ = connection.send(remote_tool_error_text(
                request_id,
                error.kind,
                &error.message,
                code,
            ));
        }
    }
}

/// Send a [`RemoteToolResponse`](desk_agent_protocol::remote_tool::RemoteToolResponse)
/// frame on the requesting central's connection (correlation rides the
/// payload's `request_id`, consumed only by the central's remote-tool observer).
pub(super) fn send_remote_tool_response(
    connection: &tokio::sync::mpsc::UnboundedSender<String>,
    response: &desk_agent_protocol::remote_tool::RemoteToolResponse,
) {
    let _ = connection.send(remote_tool_response_text(response));
}

fn remote_tool_response_text(
    response: &desk_agent_protocol::remote_tool::RemoteToolResponse,
) -> String {
    let model =
        SignalingModel::new_request(SignalingType::RemoteToolOutputUpdated, None, Some(response))
            .expect("a remote tool response is plain data");
    serde_json::to_string(&model).expect("a remote tool response is plain data")
}

/// Emit a wholesale [`RemoteToolResponse::Error`](desk_agent_protocol::remote_tool::RemoteToolResponse)
/// for `request_id`, tagged with the model-safe failure so the central loop turns
/// it into an error tool-result.
pub(super) fn send_remote_tool_error(
    connection: &tokio::sync::mpsc::UnboundedSender<String>,
    request_id: &str,
    kind: AgentErrorKind,
    reason: &str,
) {
    let _ = connection.send(remote_tool_error_text(request_id, kind, reason, None));
}

fn remote_tool_error_text(
    request_id: &str,
    kind: AgentErrorKind,
    reason: &str,
    error_code: Option<i32>,
) -> String {
    use desk_agent_protocol::remote_tool::{RemoteToolResponse, RemoteToolResponseError};
    remote_tool_response_text(&RemoteToolResponse::Error(RemoteToolResponseError {
        request_id: request_id.to_string(),
        error: AgentError {
            kind,
            message: reason.to_string(),
            // A full host is transient: the same read can be asked again.
            retryable: kind == AgentErrorKind::HostAtCapacity,
            safe_for_model: true,
            error_code,
        },
    }))
}

/// Refuse a central read before it is handled, answering only the connection
/// it arrived on. A request without a readable id cannot be correlated and is
/// dropped, as its handler does.
pub(super) fn refuse_remote_tool_request(
    ctx: &RouterContext,
    model: &SignalingModel,
    kind: AgentErrorKind,
    reason: &str,
) {
    match model.get_data::<desk_agent_protocol::remote_tool::RemoteToolRequest>() {
        Ok(request) => {
            if !ctx.connection_tx.as_ref().is_some_and(|connection| {
                ctx.worker_mgr.reply_routes().awaiting_on(
                    &request.request_id,
                    SignalingType::RemoteToolOutputUpdated,
                    connection,
                )
            }) {
                ctx.reply_to_requester(remote_tool_error_text(
                    &request.request_id,
                    kind,
                    reason,
                    None,
                ));
            }
        }
        Err(e) => log::warn!("[router] dropping malformed RemoteToolRequest: {e}"),
    }
}

/// Apply an inbound `CommandTemplateSync` from the manager: parse the payload,
/// reject an unknown wire version, and replace the operator-template cache
/// (entries are shape-validated, fail-closed, inside `replace`). The exec
/// classifier picks up the new set on the next `ConfirmExec`.
pub(super) fn handle_command_template_sync_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_agent_protocol::command_template::{
        COMMAND_TEMPLATE_SYNC_VERSION, CommandTemplateSyncPayload,
        MIN_COMMAND_TEMPLATE_SYNC_VERSION,
    };
    let payload = match model.get_data::<CommandTemplateSyncPayload>() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("[router] bad CommandTemplateSync payload: {e}");
            return Ok(());
        }
    };
    // Accept any version in the supported range; a version outside it (e.g. a
    // future version reaching an older daemon) is safely ignored. The set-narrowing
    // wire epoch — not the payload version — is what guards against a stale
    // pre-narrowing sender: `replace` rejects any frame below the current epoch
    // floor, so a payload that predates set narrowing (epoch 0) never widens the
    // cache regardless of its version.
    if !(MIN_COMMAND_TEMPLATE_SYNC_VERSION..=COMMAND_TEMPLATE_SYNC_VERSION)
        .contains(&payload.version)
    {
        log::warn!(
            "[router] ignoring CommandTemplateSync with unsupported version {}",
            payload.version
        );
        return Ok(());
    }
    let revision = payload.command_template_revision;
    let epoch = payload.epoch;
    match ctx
        .command_templates
        .replace(payload.templates, epoch, revision)
    {
        Some(accepted) => log::info!(
            "[router] applied operator command-template sync: {accepted} template(s) (epoch {epoch}, revision {revision:?})"
        ),
        None => log::info!(
            "[router] ignored stale operator command-template sync (epoch {epoch}, revision {revision:?})"
        ),
    }
    Ok(())
}

/// Apply an inbound `CommandBlocklistSync` from the manager: parse the payload,
/// reject an unknown wire version, and replace the effective-blocklist cache
/// (revision-gated, fail-closed inside `replace`). A frame with no revision is
/// dropped — the manager always stamps one, and for the blocklist a revision is
/// required to enforce monotonic ordering. The exec classifier's Step 0 picks up
/// the new set on the next classification.
/// Surface a manager-issued temporary support code to the local user and arm the
/// session's expiry teardown.
///
/// The code arrives over the manager link (the proxy accepts it only there). The daemon records it in the
/// support link state for the local UI and spawns a timer that ends the session
/// at the code's expiry — guarded by the session epoch so a stale timer from an
/// earlier session cannot tear down a newer one. The signaling proxy's support
/// loop performs the actual upstream / PC teardown when the state flips inactive.
pub(super) fn handle_support_code_issued_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_signal_facade::model::support::SupportCodeIssuedData;
    let state = ctx.support_link_state.clone();
    let request_id = model.request_id.clone();
    let Some(response_state) = model.response_state.as_ref() else {
        log::warn!("[support] ignoring SupportCodeIssued without response state");
        return Ok(());
    };
    if !response_state.is_success() {
        actix_web::rt::spawn(async move {
            if !state.settle_request(&request_id).await {
                log::warn!("[support] ignoring stale SupportCodeIssued response");
                return;
            }
            log::warn!("[support] manager refused support-code request");
            state.finish().await;
        });
        return Ok(());
    }
    let payload = match model.get_data::<SupportCodeIssuedData>() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("[support] bad SupportCodeIssued payload: {e}");
            return Ok(());
        }
    };
    let expires_at = payload.expires_at;
    let code = payload.code;
    let armed_epoch = state.epoch();
    actix_web::rt::spawn(async move {
        if !state.settle_request(&request_id).await {
            log::warn!("[support] ignoring stale SupportCodeIssued response");
            return;
        }
        log::info!("[support] manager issued temporary support code (expires_at={expires_at})");
        state.set_snapshot(code, expires_at).await;
        let now = jiff::Timestamp::now().as_second();
        let remaining = expires_at.saturating_sub(now).max(0) as u64;
        tokio::time::sleep(std::time::Duration::from_secs(remaining)).await;
        // Only tear down if this is still the same session — a manual stop or a
        // fresh start (which bumps the epoch) supersedes this timer.
        if state.epoch() == armed_epoch && state.is_active() {
            log::info!("[support] temporary support code expired; ending session");
            state.request_stop();
        }
    });
    Ok(())
}

/// Apply an inbound `RevokeAccessGrant` from the manager (the proxy accepts it
/// only on the manager link). Direct-closes every grant session this
/// host holds whose recorded generation is `≤ revoked_generation`, cutting an
/// already-established peer connection immediately after a dial-code regeneration —
/// the in-flight teardown that the `authorize` generation check alone can only
/// enforce on the session's *next* `RequestRemoteAccess`.
pub(super) async fn handle_revoke_access_grant_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_signal_facade::model::access_grant::RevokeAccessGrantData;
    let payload = match model.get_data::<RevokeAccessGrantData>() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("[grant] bad RevokeAccessGrant payload: {e}");
            return Ok(());
        }
    };
    // Session-scoped teardown (the owner ended one temporary-support session):
    // close exactly that grant session, leaving its generation-mates up. A
    // generation-scoped frame (no session id) closes the whole superseded range.
    if let Some(grant_session_id) = payload.grant_session_id.as_deref() {
        log::info!(
            "[grant] manager revoked grant session {} for device {} (reason: {})",
            grant_session_id,
            payload.target_device,
            payload.reason
        );
        pc_manager::close_grant_session(
            &ctx.pc_registry,
            &ctx.worker_mgr,
            ctx.virtual_display.as_ref(),
            grant_session_id,
            &payload.reason,
        )
        .await;
        return Ok(());
    }
    log::info!(
        "[grant] manager revoked grants for device {} at generation <= {} (reason: {})",
        payload.target_device,
        payload.revoked_generation,
        payload.reason
    );
    pc_manager::close_grants_up_to_generation(
        &ctx.pc_registry,
        &ctx.worker_mgr,
        ctx.virtual_display.as_ref(),
        payload.revoked_generation,
        &payload.reason,
    )
    .await;
    Ok(())
}

pub(super) fn handle_command_blocklist_sync_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_agent_protocol::command_blocklist::{
        COMMAND_BLOCKLIST_SYNC_VERSION, CommandBlocklistSyncPayload,
        MIN_COMMAND_BLOCKLIST_SYNC_VERSION,
    };
    let payload = match model.get_data::<CommandBlocklistSyncPayload>() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("[router] bad CommandBlocklistSync payload: {e}");
            return Ok(());
        }
    };
    if !(MIN_COMMAND_BLOCKLIST_SYNC_VERSION..=COMMAND_BLOCKLIST_SYNC_VERSION)
        .contains(&payload.version)
    {
        log::warn!(
            "[router] ignoring CommandBlocklistSync with unsupported version {}",
            payload.version
        );
        return Ok(());
    }
    // The blocklist requires a revision to enforce monotonic ordering (a stale
    // frame must never roll back a newer set, re-opening a denied command). A
    // frame without one is malformed for this type — drop it and keep the
    // current cache (which is at worst the built-in floor).
    let Some(revision) = payload.command_blocklist_revision else {
        log::warn!("[router] dropping CommandBlocklistSync without a revision");
        return Ok(());
    };
    match ctx.command_blocklist.replace(payload.rules, revision) {
        Some(count) => log::info!(
            "[router] applied command-blocklist sync: {count} effective rule(s) (revision {revision})"
        ),
        None => {
            log::warn!("[router] command-blocklist sync at revision {revision} rejected as stale")
        }
    }
    Ok(())
}
