//! Inbound frame dispatch and execution lifecycle forwarding.

use super::*;

/// Signaling types only the manager sends. Each one writes device-wide state with
/// a single revision or generation space (command templates and blocklist, the AI
/// Agent settings, support codes, access-grant generations), so a second
/// central must never be able to push them: a higher revision from it would make
/// every later manager sync look stale, and a grant teardown would close sessions
/// another central minted. They are accepted only on the manager link.
pub(super) fn is_manager_only(t: SignalingType) -> bool {
    matches!(
        t,
        SignalingType::SyncCommandTemplates
            | SignalingType::SyncCommandBlocklist
            | SignalingType::SupportCodeIssued
            | SignalingType::RevokeAccessGrant
            | SignalingType::UpdateAiAgentSettings
    )
}

/// Apply ownership before heartbeat, lock acknowledgement or authorization handling.
pub(super) fn parse_inbound(bytes: &[u8], ctx: &RouterContext) -> Option<SignalingModel> {
    let model: SignalingModel = serde_json::from_slice(bytes)
        .inspect_err(|_| warn!("[Proxy] Dropping malformed signaling text"))
        .ok()?;
    let identity = ctx.file_recovery_authority.as_deref();
    if model.signaling_type == SignalingType::ExecuteEdgePlan
        && let Some(anchor) = model
            .get_raw_data()
            .as_ref()
            .and_then(|data| data.pointer("/inner/session_connection_id"))
            .and_then(serde_json::Value::as_str)
        && let Some(owner) = ctx.upstreams.owner_of(anchor)
        && Some(owner.identity.as_ref()) != identity
    {
        warn!("[Proxy] Dropping execution with foreign session anchor");
        return None;
    }
    let source = model.from_connection_id.as_deref();
    let admitted = match model.signaling_type {
        SignalingType::HeartbeatAcknowledged
        | SignalingType::RemoteAccessLockUpdated
        | SignalingType::RemotePeerTerminationResolved
        | SignalingType::InterruptDesktopActions
        | SignalingType::VerifyDesktopObservation
        | SignalingType::DisplayCollaborationAnnotation => source.is_none(),
        SignalingType::ConnectionRemoved => source
            .zip(identity)
            .is_some_and(|(id, identity)| ctx.upstreams.end(id, identity)),
        _ => source
            .is_none_or(|id| identity.is_some_and(|identity| ctx.upstreams.claim(id, identity))),
    };
    if !admitted {
        log::debug!(
            "[Proxy] Dropping {:?} outside the upstream's browser scope",
            model.signaling_type
        );
    }
    admitted.then_some(model)
}

#[cfg(test)]
pub(in crate::daemon) async fn handle_inbound_signaling_text(
    text: String,
    ctx: &RouterContext,
) -> InboundOutcome {
    let Some(model) = parse_inbound(text.as_bytes(), ctx) else {
        return InboundOutcome::Continue;
    };
    handle_inbound_frame(model, ctx).await
}

pub(super) async fn handle_inbound_frame(
    parsed: SignalingModel,
    router_ctx: &RouterContext,
) -> InboundOutcome {
    // Registration rejection: intercept direct central `Error(-1)` frames
    // according to `router_ctx.admission_origin` before the router swallows
    // `Error` frames. Peer-originated `Error` frames (`from_connection_id.is_some()`)
    // are rejected inside `fatal_registration_reject`.
    if let Some((error_code, message)) =
        fatal_registration_reject(&parsed, &router_ctx.admission_origin)
    {
        return InboundOutcome::FatalReject {
            error_code,
            message,
        };
    }

    if is_manager_only(parsed.signaling_type) && router_ctx.manager_credential_link.is_none() {
        warn!(
            "[Proxy] Dropping {:?}: only the manager link may send it",
            parsed.signaling_type
        );
        return InboundOutcome::Continue;
    }

    let expected_audience = {
        let s = router_ctx.settings.read().await;
        s.system.get_client_id().unwrap_or_default()
    };
    let now = desk_utils::datetime::rfc3339(jiff::Timestamp::now());

    // `EdgeExecRequest` uses a dedicated authorization gate: a trusted-but-
    // invalid request is answered with a synthesized denied result (so the
    // central pending entry resolves) rather than silently dropped.
    if parsed.signaling_type == SignalingType::ExecuteEdgePlan {
        match gate_edge_exec_frame(parsed, &expected_audience, &now) {
            EdgeExecGateOutcome::Pass(unwrapped, block) => {
                let effective_ctx = RouterContext {
                    inbound_authz: Some(block),
                    ..router_ctx.clone()
                };
                if let Err(e) = signaling_router::route(&unwrapped, &effective_ctx).await {
                    warn!("[Proxy] router handler failed for EdgeExecRequest: {e}");
                }
            }
            EdgeExecGateOutcome::Denied { request_id, reason } => {
                warn!("[Proxy] EdgeExecRequest denied ({reason}); replying denied result");
                signaling_router::send_edge_execution_completed(
                    router_ctx.connection_tx.as_ref(),
                    &request_id,
                    desk_agent_protocol::edge_exec::EdgeExecDisposition::RejectedBeforeDispatch {
                        error: desk_agent_protocol::edge_exec::EdgeExecDisposition::safe_error(
                            desk_agent_protocol::AgentErrorKind::PermissionDenied,
                            reason,
                            false,
                        ),
                    },
                );
            }
            EdgeExecGateOutcome::Drop(reason) => {
                warn!("[Proxy] Dropping EdgeExecRequest: {reason}");
            }
        }
        return InboundOutcome::Continue;
    }

    // `RemoteToolRequest` carries an optional authorization
    // wrapper: bare from the enterprise-manager path, wrapped from an OSS signal
    // central brain. Validate-and-unwrap when wrapped, pass through when bare.
    // The router handlers parse the inner payload either way, so unwrapping here
    // keeps them untouched.
    if parsed.signaling_type == SignalingType::InvokeRemoteTool {
        match gate_optional_central_wrapper(parsed, &expected_audience, &now) {
            AuthzGateOutcome::Pass(unwrapped, authz) => {
                let effective_ctx;
                let ctx_ref = match authz {
                    Some(block) => {
                        effective_ctx = RouterContext {
                            inbound_authz: Some(block),
                            ..router_ctx.clone()
                        };
                        &effective_ctx
                    }
                    None => router_ctx,
                };
                if let Err(e) = signaling_router::route(&unwrapped, ctx_ref).await {
                    warn!(
                        "[Proxy] router handler failed for {:?}: {e}",
                        unwrapped.signaling_type
                    );
                }
            }
            AuthzGateOutcome::Drop(reason) => {
                warn!("[Proxy] Dropping central plumbing frame: {reason}");
            }
        }
        return InboundOutcome::Continue;
    }

    // `RequestRemoteAccess` must carry a valid capability-ceiling stamp. The
    // validated stamp rides into the router via the context so the
    // freshly-created session inherits its restriction / ceiling.
    if parsed.signaling_type == SignalingType::RequestRemoteAccess {
        match gate_request_remote_frame(parsed, &expected_audience, &now) {
            RequestRemoteGateOutcome::Pass(unwrapped, authz) => {
                let effective_ctx = RouterContext {
                    inbound_request_remote_authz: Some(authz),
                    ..router_ctx.clone()
                };
                if let Err(e) = signaling_router::route(&unwrapped, &effective_ctx).await {
                    warn!("[Proxy] router handler failed for RequestRemoteAccess: {e}");
                }
            }
            RequestRemoteGateOutcome::Drop(reason) => {
                warn!("[Proxy] Dropping RequestRemoteAccess: {reason}");
            }
        }
        return InboundOutcome::Continue;
    }

    // `StartTerminal` carries the same capability-ceiling stamp as
    // `RequestRemoteAccess` (it is the admission-establishing frame for the
    // distinct terminal WS). The validated stamp rides into the router via the
    // context so `handle_start_terminal_inbound` can register the connection's
    // ceiling + admission + grant index.
    if parsed.signaling_type == SignalingType::StartTerminal {
        match gate_start_terminal_frame(parsed, &expected_audience, &now) {
            RequestRemoteGateOutcome::Pass(unwrapped, authz) => {
                let effective_ctx = RouterContext {
                    inbound_start_terminal_authz: Some(authz),
                    ..router_ctx.clone()
                };
                if let Err(e) = signaling_router::route(&unwrapped, &effective_ctx).await {
                    warn!("[Proxy] router handler failed for StartTerminal: {e}");
                }
            }
            RequestRemoteGateOutcome::Drop(reason) => {
                warn!("[Proxy] Dropping StartTerminal: {reason}");
            }
        }
        return InboundOutcome::Continue;
    }

    let (parsed, authz) = match gate_authz_frame(parsed, &expected_audience, &now) {
        AuthzGateOutcome::Pass(m, authz) => (m, authz),
        AuthzGateOutcome::Drop(reason) => {
            warn!("[Proxy] Dropping AI frame: {reason}");
            return InboundOutcome::Continue;
        }
    };

    // A validated central authorization rides into the handlers via a per-call
    // clone of the router context (cheap: the context is Arc-backed), keeping
    // `route()` and the AI handler signatures untouched.
    let effective_ctx;
    let ctx_ref = if authz.is_some() {
        effective_ctx = RouterContext {
            inbound_authz: authz,
            ..router_ctx.clone()
        };
        &effective_ctx
    } else {
        router_ctx
    };

    if let Err(e) = signaling_router::route(&parsed, ctx_ref).await {
        warn!(
            "[Proxy] router handler failed for {:?}: {e}; dropping unrouted message",
            parsed.signaling_type,
        );
    }

    InboundOutcome::Continue
}

/// Send an `ExecLifecycle(625)` about one execution to whoever asked for it.
///
/// Notification-style and best-effort: these frames report progress, and the
/// authoritative answer is always a state query against the ledger. Dropping one
/// therefore costs nothing an upstream would act on.
pub(crate) fn send_exec_lifecycle(
    ctx: &RouterContext,
    execution_generation: &str,
    to_connection_id: Option<String>,
    event: ExecLifecycleEvent,
) {
    let payload = ExecLifecyclePayload {
        execution_generation: execution_generation.to_string(),
        event,
    };
    let data = match serde_json::to_value(&payload) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("[exec-lifecycle] could not serialise the frame: {e}");
            return;
        }
    };
    let frame = SignalingModel::new(
        execution_generation,
        SignalingType::ExecutionProgressUpdated,
        None,
        to_connection_id,
        Some(data),
        None,
    );
    match serde_json::to_string(&frame) {
        Ok(text) => {
            if let Some(browser) = frame.to_connection_id.as_deref() {
                ctx.upstreams.to_browser(browser, text);
            } else if let Some(route) = ctx
                .edge_exec_pending
                .lock()
                .unwrap()
                .get(execution_generation)
            {
                let _ = route.connection.send(text);
            }
        }
        Err(e) => log::warn!("[exec-lifecycle] could not serialise the frame: {e}"),
    }
}
