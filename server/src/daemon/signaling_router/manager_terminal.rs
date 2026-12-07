use super::*;

pub(super) async fn handle_manager_system_info_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let connection_id = optional_from_connection_id(model);
    let payload = ManagerRequestRefPayload {
        request_id: model.request_id.clone(),
        connection_id: connection_id.clone(),
    };
    let result = if let Some(connection_id) = connection_id.as_deref() {
        ctx.worker_mgr
            .send_to_connection_worker(connection_id, ServiceToWorker::GetSystemInfo(payload))
            .await
    } else {
        Err("GetSystemInfo has no selected desktop session".to_string())
    };
    if let Err(e) = result {
        log::warn!("[router] failed to send typed GetSystemInfo: {e}");
    }
    Ok(())
}

pub(super) async fn handle_manager_file_list_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "ListFiles") else {
        return Ok(());
    };
    let params = match model.get_data::<FileListParams>() {
        Ok(p) => p,
        Err(e) => {
            log::warn!(
                "[router] ListFiles payload parse failed for {connection_id:?}: {e}; \
                 rejecting (request_id={})",
                model.request_id,
            );
            emit_error_response(
                ctx,
                model,
                DeskErrorCode::INVALID_PARAMS,
                "invalid file list payload",
            );
            return Ok(());
        }
    };
    let payload = ListFilesPayload {
        request_id: model.request_id.clone(),
        connection_id: connection_id.to_string(),
        params,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::ListFiles(payload))
        .await
    {
        log::warn!("[router] failed to send typed ListFiles: {e}");
    }
    Ok(())
}

pub(super) async fn handle_manager_file_delete_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "DeleteFile") else {
        return Ok(());
    };
    let request = match model.get_data::<DeleteFileRequest>() {
        Ok(r) => r,
        Err(e) => {
            log::warn!(
                "[router] DeleteFile payload parse failed for {connection_id:?}: {e}; \
                 rejecting (request_id={})",
                model.request_id,
            );
            emit_error_response(
                ctx,
                model,
                DeskErrorCode::INVALID_PARAMS,
                "invalid file delete payload",
            );
            return Ok(());
        }
    };
    let payload = DeleteFilePayload {
        request_id: model.request_id.clone(),
        connection_id: connection_id.to_string(),
        request,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::DeleteFile(payload))
        .await
    {
        log::warn!("[router] failed to send typed DeleteFile: {e}");
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::SYSTEM_ERROR,
            "no desktop session for this connection",
        );
    }
    Ok(())
}

pub(super) async fn handle_manager_directory_create_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "CreateDirectory") else {
        return Ok(());
    };
    let request = match model.get_data::<CreateDirectoryRequest>() {
        Ok(r) => r,
        Err(e) => {
            log::warn!(
                "[router] CreateDirectory payload parse failed for {connection_id:?}: {e}; \
                 rejecting (request_id={})",
                model.request_id,
            );
            emit_error_response(
                ctx,
                model,
                DeskErrorCode::INVALID_PARAMS,
                "invalid create directory payload",
            );
            return Ok(());
        }
    };
    let payload = CreateDirectoryPayload {
        request_id: model.request_id.clone(),
        connection_id: connection_id.to_string(),
        request,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::CreateDirectory(payload))
        .await
    {
        log::warn!("[router] failed to send typed CreateDirectory: {e}");
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::SYSTEM_ERROR,
            "no desktop session for this connection",
        );
    }
    Ok(())
}

// ---- Terminal-plane typed-IPC dispatch helpers ----
//
// The 5 inbound terminal request types share the same skeleton as the
// manager-plane helpers — pull `from_connection_id`, build the typed
// `ServiceToWorker::*Request` payload, ship it via
// `WorkerManager::send_to_worker`. Differences are only in payload
// type and whether the inbound model carries a body / a request_id.
// Errors are non-fatal for the WS connection: parse / send failures
// log + drop.

pub(super) async fn handle_start_terminal_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "StartTerminal") else {
        return Ok(());
    };
    let manager_permit = if let Some(link) = ctx.manager_credential_link.as_ref() {
        match link.begin_admission(connection_id).await {
            Ok(permit) => Some(permit),
            Err(crate::daemon::manager_credential_scope::AdmissionRejection::AwaitingProof) => {
                super::send_manager_admission_retry(ctx, model);
                return Ok(());
            }
            Err(crate::daemon::manager_credential_scope::AdmissionRejection::Terminal) => {
                return Ok(());
            }
        }
    } else {
        None
    };
    let session = match model.get_data::<StartTerminalSession>() {
        Ok(s) => s,
        Err(e) => {
            log::warn!(
                "[router] StartTerminal payload parse failed for {connection_id}: {e}; \
                 dropping (request_id={})",
                model.request_id,
            );
            return Ok(());
        }
    };
    let selected_session = match ctx.worker_mgr.resolve_session_target(
        crate::daemon::session_target::SessionCapability::Terminal,
        session.session_target_id.as_deref(),
    ) {
        Ok(session) => session,
        Err(error) => {
            emit_session_target_error(
                ctx,
                model,
                crate::daemon::session_target::SessionCapability::Terminal,
                error,
            );
            return Ok(());
        }
    };
    if let Some(selected) = selected_session.as_ref()
        && let Err(error) = ctx
            .worker_mgr
            .bind_connection_target(connection_id, selected)
    {
        emit_error_response(ctx, model, DeskErrorCode::INVALID_STATE, &error);
        return Ok(());
    }
    // The terminal WS is a distinct connection that never does a `RequestRemoteAccess`, so
    // this is its admission-establishing frame: register the connection's capability
    // ceiling + admission (+ grant index) from the validated stamp before shipping
    // the request to the worker, so the worker-side `meet(ceiling, global)` gate
    // enforces it from the very first terminal request. Fail-closed: a capped ceiling
    // that cannot reach the worker refuses the terminal (never starts it ceiling-less).
    if !register_terminal_admission(ctx, connection_id).await {
        ctx.worker_mgr.clear_connection_target(connection_id);
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::INVALID_STATE,
            "terminal admission could not be established",
        );
        return Ok(());
    }
    if let Some(authz) = ctx.inbound_start_terminal_authz.as_ref() {
        ctx.host_control_hub
            .host_activity()
            .ensure_session(connection_id, authz.actor.clone());
    }

    let payload = StartTerminalPayload {
        request_id: model.request_id.clone(),
        connection_id: connection_id.to_string(),
        session,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::StartTerminal(payload))
        .await
    {
        ctx.worker_mgr.clear_connection_target(connection_id);
        log::warn!("[router] failed to send typed StartTerminal: {e}");
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::REMOTE_DESK_OFFLINE,
            "terminal worker is unavailable",
        );
        pc_manager::force_disconnect_connection(
            &ctx.pc_registry,
            &ctx.worker_mgr,
            ctx.virtual_display.as_ref(),
            connection_id,
            "terminal-start-dispatch-failed",
        )
        .await;
        return Ok(());
    }
    if let Some(permit) = manager_permit
        && !permit.commit().await
    {
        pc_manager::force_disconnect_connection(
            &ctx.pc_registry,
            &ctx.worker_mgr,
            ctx.virtual_display.as_ref(),
            connection_id,
            "manager-credential-terminal-admission-fenced",
        )
        .await;
    }
    Ok(())
}

/// Register a terminal connection's admission, worker ceiling, and grant index from
/// the validated `StartTerminal` stamp (the terminal analogue of what
/// `handle_request_remote` does for a control connection). Returns `false` — refuse
/// the terminal — when a capped ceiling fails to reach the worker (fail-closed:
/// a terminal must never run with no worker-side cap, which would fall back to the
/// host global) or when the frame carries no stamp. A stamp with
/// `access_ceiling: None` is an owner session.
pub(super) async fn register_terminal_admission(ctx: &RouterContext, connection_id: &str) -> bool {
    match ctx.inbound_start_terminal_authz.as_ref() {
        Some(authz) => {
            if let Some(ceiling) = authz.access_ceiling.as_ref() {
                if let Err(e) = ctx
                    .worker_mgr
                    .send_to_connection_worker(
                        connection_id,
                        ServiceToWorker::SetConnectionCeiling(
                            desk_ipc_protocol::message::SetConnectionCeilingPayload {
                                connection_id: connection_id.to_string(),
                                ceiling: Some(ceiling.clone()),
                            },
                        ),
                    )
                    .await
                {
                    log::warn!(
                        "[router] StartTerminal ceiling registration failed for {connection_id}: \
                         {e}; refusing terminal"
                    );
                    return false;
                }
                ctx.pc_registry
                    .record_admission_with_origin(
                        connection_id,
                        pc_manager::Admission::Capped(ceiling.clone()),
                        ctx.admission_origin.clone(),
                    )
                    .await;
            } else {
                ctx.pc_registry
                    .record_admission_with_origin(
                        connection_id,
                        pc_manager::Admission::OwnerFull,
                        ctx.admission_origin.clone(),
                    )
                    .await;
            }
            // Index a capped terminal under its grant so a directed revocation /
            // dial-code regeneration tears it down with the rest of the session.
            if let Some(gsid) = authz.grant_session_id.as_deref() {
                ctx.pc_registry
                    .index_grant_connection(gsid, authz.generation, connection_id)
                    .await;
            }
        }
        // The proxy forwards a `StartTerminal` only with a validated stamp; one
        // that reaches here without it is refused rather than admitted as owner.
        None => {
            log::warn!("[router] StartTerminal without a stamp for {connection_id}; refusing");
            return false;
        }
    }
    ctx.pc_registry
        .mark_terminal_connection(connection_id)
        .await;
    true
}

pub(super) async fn handle_send_data_to_terminal_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "SendTerminalInput") else {
        return Ok(());
    };
    let data = match model.get_data_with_type::<TerminalInputData>() {
        Ok(Some(d)) => d,
        Ok(None) => {
            // Empty payload — match the legacy handler's silent ignore.
            return Ok(());
        }
        Err(e) => {
            log::warn!(
                "[router] SendTerminalInput payload parse failed for {connection_id}: {e}; \
                 dropping (request_id={})",
                model.request_id,
            );
            return Ok(());
        }
    };
    let payload = SendTerminalInputPayload {
        connection_id: connection_id.to_string(),
        data,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::SendTerminalInput(payload))
        .await
    {
        log::warn!("[router] failed to send typed SendTerminalInput: {e}");
    }
    Ok(())
}

pub(super) async fn handle_resize_terminal_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "ResizeTerminal") else {
        return Ok(());
    };
    let data = match model.get_data_with_type::<TerminalResizeData>() {
        Ok(Some(d)) => d,
        Ok(None) => return Ok(()),
        Err(e) => {
            log::warn!(
                "[router] ResizeTerminal payload parse failed for {connection_id}: {e}; \
                 dropping (request_id={})",
                model.request_id,
            );
            return Ok(());
        }
    };
    let payload = ResizeTerminalPayload {
        connection_id: connection_id.to_string(),
        data,
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::ResizeTerminal(payload))
        .await
    {
        log::warn!("[router] failed to send typed ResizeTerminal: {e}");
    }
    Ok(())
}

pub(super) async fn handle_close_terminal_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let Some(connection_id) = require_from_connection_id(model, "CloseTerminal") else {
        return Ok(());
    };
    let payload = CloseTerminalPayload {
        connection_id: connection_id.to_string(),
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(connection_id, ServiceToWorker::CloseTerminal(payload))
        .await
    {
        log::warn!("[router] failed to send typed CloseTerminal: {e}");
    }

    // Clear the terminal connection's whole capability footprint so nothing survives
    // its close: worker ceiling, admission, grant index, terminal mark. Gated on the
    // terminal marker so a stray `CloseTerminal` from a non-terminal connection can
    // never clear that connection's admission. The connection id is a fresh UUID
    // (never reused), but clearing promptly also bounds the maps' growth.
    if ctx.pc_registry.is_terminal_connection(connection_id).await {
        if let Err(e) = ctx
            .worker_mgr
            .send_to_connection_worker(
                connection_id,
                ServiceToWorker::SetConnectionCeiling(
                    desk_ipc_protocol::message::SetConnectionCeilingPayload {
                        connection_id: connection_id.to_string(),
                        ceiling: None,
                    },
                ),
            )
            .await
        {
            log::debug!(
                "[router] terminal ceiling clear for {connection_id} did not reach worker: {e}"
            );
        }
        ctx.pc_registry.clear_admission(connection_id).await;
        ctx.pc_registry
            .unindex_grant_connection(connection_id)
            .await;
        ctx.pc_registry
            .unmark_terminal_connection(connection_id)
            .await;
        ctx.worker_mgr.clear_connection_target(connection_id);
    }
    Ok(())
}

pub(super) async fn handle_list_terminal_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let dispatch_id = if model.from_connection_id.is_none() {
        let kind = SignalingType::TerminalCommandsListed;
        let lost = SignalingModel::error(
            &model.request_id,
            kind,
            None,
            None,
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "the terminal worker exited",
        )
        .expect("terminal worker loss");
        let Some(id) = register_central_reply(ctx, model, kind, lost) else {
            return Ok(());
        };
        id
    } else {
        model.request_id.clone()
    };
    let payload = ListTerminalCommandsPayload {
        request_id: dispatch_id.clone(),
        connection_id: optional_from_connection_id(model),
    };
    let dispatch = match ctx.worker_mgr.resolve_session_target(
        crate::daemon::session_target::SessionCapability::Terminal,
        None,
    ) {
        Ok(Some(session)) => {
            ctx.worker_mgr
                .send_to_session_worker(&session, ServiceToWorker::ListTerminalCommands(payload))
                .await
        }
        Ok(None) => {
            // Portable/DeskServer retain the anonymous single-worker adapter.
            ctx.worker_mgr
                .send_to_worker(ServiceToWorker::ListTerminalCommands(payload))
                .await
        }
        Err(error) => {
            if model.from_connection_id.is_none() {
                ctx.worker_mgr.reply_routes().take(&dispatch_id);
            }
            emit_session_target_error(
                ctx,
                model,
                crate::daemon::session_target::SessionCapability::Terminal,
                error,
            );
            return Ok(());
        }
    };
    if let Err(e) = dispatch {
        if model.from_connection_id.is_none() {
            ctx.worker_mgr.reply_routes().take(&dispatch_id);
        }
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "the terminal worker is unavailable",
        );
        log::debug!("[router] failed to send typed ListTerminalCommands: {e}");
    }
    Ok(())
}

// ---- AI agent plane typed-IPC dispatch ----
//
// Inbound `InvokeAgentCapability` from a control end carries the
// non-authoritative `desk_agent_protocol::AgentRequestData` (operation +
// reason). The daemon two-phase-parses the operation against its
// supported-kind set (so an unknown *newer* kind degrades to
// `UnsupportedCapability` instead of failing serde), derives the
// capability from the input, authorizes it against a server-computed
// scope, stamps every trusted field, and ships a typed
// `ServiceToWorker::InvokeAgentCapability` to the worker. Any rejection short-
// circuits with an outbound `AgentCapabilityCompleted(AgentOutcome::Err)`; the
// route itself always returns `Ok(())` (the control-end-visible failure
// is the outcome we already emitted).

/// Outer `OperationInput` tags this build understands. A control end on
/// a newer protocol may send a kind outside this set; the two-phase
/// parse turns that into `UnsupportedCapability`.
pub(super) const SUPPORTED_OPERATION_KINDS: &[&str] = &["read_context", "exec"];

/// Inner `ContextKind` tags (the supported read capabilities) this build
/// can collect. The unknown-kind check descends to this level because
/// the permission point is nested — `operation.input.kind` is only the
/// `read_context` / `exec` dispatch layer; the real capability is
/// `operation.input.params.kind.kind`.
pub(super) const SUPPORTED_READ_KINDS: &[&str] = &[
    "system_info",
    "process_list",
    "network_ports",
    "service_status",
    "log_recent",
    "container_list",
    "container_inspect",
    "container_logs",
    "screen_capture_current",
    "desktop_session_inspect",
    "desktop_ui_inspect",
    "office_document_inspect",
];
