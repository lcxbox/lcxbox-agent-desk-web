use super::*;
use desk_agent_protocol::desktop_assistance::DesktopActionBinding;

// The model may have spent a long time waiting for an approval. Check the
// original owner PC at handoff even when the host sent no video frame.
async fn desktop_action_allowed(ctx: &RouterContext, binding: &DesktopActionBinding) -> bool {
    // The Linux desktop probe invokes loginctl.
    let manager = ctx.worker_mgr.clone();
    let secure = tokio::task::spawn_blocking(move || manager.is_secure_desktop_active())
        .await
        .unwrap_or(true);
    desktop_source_current(ctx, binding, secure).await
}

pub(super) async fn desktop_source_current(
    ctx: &RouterContext,
    binding: &DesktopActionBinding,
    secure: bool,
) -> bool {
    use desk_agent_protocol::desktop_observation::DesktopObservationDenyReason as Deny;
    !secure
        && matches!(
            ctx.pc_registry
                .verify_desktop_observation_session(
                    &binding.controller_connection_id,
                    &binding.connection_epoch,
                    &ctx.admission_origin,
                )
                .await,
            Ok(_) | Err(Deny::NoActiveVideo | Deny::MediaPaused)
        )
        && ctx
            .upstreams
            .owner_of(&binding.controller_connection_id)
            .is_some_and(|owner| {
                owner.active
                    && Some(owner.identity.as_ref()) == ctx.file_recovery_authority.as_deref()
            })
}

/// Handle an inbound `EdgeExecRequest` from a central (manager or OSS signal).
/// The frame has already passed the proxy's dedicated authz gate (which
/// unwrapped the inner [`ExecPlan`] and set `ctx.inbound_authz`). This re-
/// validates the plan (PEP) and, on success, dispatches it to the worker
/// correlated as an edge execution; every exit emits exactly one
/// `EdgeExecResult` so the central pending entry always resolves.
pub(super) async fn handle_edge_exec_request_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let request_id = model.request_id.clone();

    // The dedicated authz gate sets `inbound_authz` on success; its absence here
    // is a routing fault. Reject (definitely not executed) rather than dispatch
    // an unauthorized plan.
    let Some(authz) = ctx.inbound_authz.clone() else {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::PermissionDenied,
                    "pep_rejected:missing_authorization",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    };

    // The frame carries a source-tagged envelope, never a bare `ExecPlan`: the
    // daemon re-classifies the original agent input to reproduce the plan. A
    // missing or unknown tag / missing agentic input is a decode error → rejected.
    let payload = match model.get_data::<EdgeExecRequestPayload>() {
        Ok(p) => p,
        Err(e) => {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                &request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::InvalidInput,
                        &format!(
                            "pep_rejected:malformed_plan:{}",
                            crate::daemon::frame_decode::payload_error_summary(&e)
                        ),
                        false,
                        true,
                    ),
                },
            );
            return Ok(());
        }
    };
    if !ctx.settings.read().await.ai_agent.enabled {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::UnsupportedCapability,
                    "AI Agent is disabled on this device",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }

    let carrier_id = payload.carrier_id().map(str::to_string);
    if payload.plan().io_mode.is_pty() != carrier_id.as_ref().is_some_and(|id| !id.is_empty()) {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::InvalidInput,
                    "pep_rejected:interactive_carrier_mismatch",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }
    // A background task outlives every carrier, so it never runs in a PTY.
    if payload.plan().run_mode.is_background() && payload.plan().io_mode.is_pty() {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::InvalidInput,
                    "pep_rejected:background_interactive",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }

    // Bind the plan's identifiers to the authz-validated frame. The authz block was
    // validated against `request_id` (the frame id) by the proxy gate, and the worker
    // is correlated on that same `request_id`; a plan whose own dispatch id names a
    // *different* attempt, or that carries an empty `approval_id`, is malformed — the
    // daemon must not let a plan self-report an id that diverges from the one the
    // authz proof covers, nor dispatch a plan with no approval token. The whole-draft
    // re-render can never catch these fields (they are not on the draft), so gate
    // them here.
    //
    // The frame id is bound to `execution_generation`, the per-dispatch axis, not to
    // `exec_request_id`. The task id is stable across retries by design, so requiring
    // it to equal a per-delivery frame id would force it to change on every retry and
    // collapse the two axes back into one. The task id is still checked, just for
    // presence: a plan that names no task cannot be reconciled with anything.
    {
        let plan = payload.plan();
        if plan.execution_generation != request_id {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                &request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::InvalidInput,
                        "pep_rejected:execution_generation_mismatch",
                        false,
                        true,
                    ),
                },
            );
            return Ok(());
        }
        if plan.exec_request_id.0.is_empty() {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                &request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::InvalidInput,
                        "pep_rejected:missing_exec_request_id",
                        false,
                        true,
                    ),
                },
            );
            return Ok(());
        }
        if plan.approval_id.0.is_empty() {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                &request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::ApprovalRequired,
                        "pep_rejected:missing_approval_id",
                        false,
                        true,
                    ),
                },
            );
            return Ok(());
        }
    }

    // Exec must be runnable in this startup mode. The manager's pre-claim version
    // gate normally prevents dispatch to a daemon that cannot execute, but a PEP
    // must never assume the PDP got it right.
    let execution_available = ctx.exec_supported || ctx.worker_mgr.uses_session_targeting();
    if !execution_available {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::UnsupportedPlatform,
                    "pep_rejected:exec_unsupported_in_mode",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }

    // The device's command switch is read at dispatch, so turning it off after
    // a preview or approval still stops the command before worker handoff.
    let local_policy = ctx.settings.read().await.ai_policy.clone();
    if !local_policy.exec_enabled {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::PermissionDenied,
                    "pep_rejected:execution_disabled",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }
    // Unattended execution is an owner-interactive admission for a
    // non-interactive command.
    if let desk_agent_protocol::exec::ExecAuthorization::OwnerNoReview(proof) =
        &payload.plan().authorization
        && (proof.validate().is_err()
            || payload.plan().io_mode.is_pty()
            || authz.exec_admission_policy
                != desk_agent_protocol::authz::ExecAdmissionPolicy::OwnerInteractive
            || authz.actor.user_id.is_none())
    {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::PermissionDenied,
                    "pep_rejected:unattended_command_not_authorized",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }

    // A command without approval runs only as the owner's own
    // non-interactive action; the re-classification below rechecks the
    // exemption on this device's plan.
    if matches!(
        payload.plan().authorization,
        desk_agent_protocol::exec::ExecAuthorization::ApprovalExemption(_)
    ) && (carrier_id.as_ref().is_some_and(|id| !id.is_empty())
        || authz.exec_admission_policy
            != desk_agent_protocol::authz::ExecAdmissionPolicy::OwnerInteractive
        || authz.actor.user_id.is_none())
    {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(
                    AgentErrorKind::PermissionDenied,
                    "pep_rejected:approval_exemption_not_authorized",
                    false,
                    true,
                ),
            },
        );
        return Ok(());
    }

    let templates = ctx.command_templates.snapshot();
    let effective_blocklist = ctx.command_blocklist.snapshot();
    let EdgeExecRequestPayload::Agentic {
        plan,
        validation_input,
        secrets,
        ..
    } = &payload;
    if let Some(reason) = pep_secret_checks(plan, secrets, ctx.receives_secrets) {
        log::warn!("[edge-exec] PEP rejected plan for request {request_id}: {reason}");
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(AgentErrorKind::PermissionDenied, &reason, false, true),
            },
        );
        return Ok(());
    }
    let mut validation_input = validation_input.clone();
    desk_diagnose_core::exec_tools::apply_exec_runtime_ceiling(
        &mut validation_input,
        local_policy
            .max_command_runtime_seconds()
            .saturating_mul(1_000),
    );
    let rejection = validate_agentic_edge_exec(
        plan,
        &validation_input,
        authz.exec_admission_policy,
        authz.max_risk,
        &templates,
        &effective_blocklist,
    );
    if let Some(reason) = rejection {
        log::warn!("[edge-exec] PEP rejected plan for request {request_id}: {reason}");
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            &request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(AgentErrorKind::RiskBlocked, &reason, false, true),
            },
        );
        return Ok(());
    }

    // Preserve only the opaque control-connection anchor before dropping the
    // daemon-only validation envelope. The host resolves that connection through
    // its own immutable connection→session binding; no central component sees a
    // platform session key.
    let session_connection_id = payload.session_connection_id().map(str::to_string);
    let file_recovery = exec_file_recovery_binding(ctx, &authz, payload.plan());
    // The released secret values travel beside the plan to the worker only.
    let EdgeExecRequestPayload::Agentic { plan, secrets, .. } = payload;
    dispatch_edge_exec_plan(
        ctx,
        &request_id,
        plan,
        session_connection_id.as_deref(),
        carrier_id,
        file_recovery,
        secrets,
    )
    .await;
    Ok(())
}

/// The device-resolved backup namespace of the authorized frame's
/// conversation, when the trusted central registered one for it.
fn file_recovery_context(
    ctx: &RouterContext,
    authz: &desk_agent_protocol::authz::AuthorizationBlock,
) -> Option<desk_ipc_protocol::message::FileRecoveryExecutionContext> {
    let authority = ctx.file_recovery_authority.as_ref()?;
    let conversation_id = authz.session_id.as_ref().filter(|session| {
        !session.is_empty() && session.len() <= 512 && !session.chars().any(char::is_control)
    })?;
    let registration = authz.file_recovery_registration.as_ref()?;
    (registration.authority == *authority
        && !registration.os_user.is_empty()
        && registration.os_user.len() <= 128
        && !registration.os_user.chars().any(char::is_control))
    .then(
        || desk_ipc_protocol::message::FileRecoveryExecutionContext {
            snapshot_input: authz.snapshot_input.clone(),
            execution_epoch: registration.execution_epoch,
            authority: authority.clone(),
            conversation_id: conversation_id.clone(),
            os_user: registration.os_user.clone(),
        },
    )
}

/// Backup scope of a plan with snapshot roots: the frame's recovery context,
/// the authorized device and the acting user, as a sealed Computer Action
/// names them. Plans without roots never snapshot.
pub(super) fn exec_file_recovery_binding(
    ctx: &RouterContext,
    authz: &desk_agent_protocol::authz::AuthorizationBlock,
    plan: &ExecPlan,
) -> Option<desk_ipc_protocol::message::ExecFileRecoveryBinding> {
    if plan.snapshot_roots.is_empty() {
        return None;
    }
    Some(desk_ipc_protocol::message::ExecFileRecoveryBinding {
        recovery: file_recovery_context(ctx, authz)?,
        device: authz.audience.clone(),
        owner: authz.actor.user_id?.to_string(),
    })
}

/// Dispatch a PEP-validated edge [`ExecPlan`] to the worker, correlated so the
/// worker's `WorkerToService::ExecutionCompleted` is relayed back to the trusted central as a
/// `EdgeExecResult(Executed{..})` (see the proxy's `ExecutionCompleted` handler). On a
/// send failure the plan never reached the worker, so the change definitely did
/// not run → `DispatchFailedBeforeWorker`.
pub(super) async fn dispatch_edge_exec_plan(
    ctx: &RouterContext,
    request_id: &str,
    plan: ExecPlan,
    session_connection_id: Option<&str>,
    carrier_id: Option<String>,
    file_recovery: Option<desk_ipc_protocol::message::ExecFileRecoveryBinding>,
    secrets: desk_agent_protocol::edge_exec::SecretValues,
) {
    // A ServiceDaemon can host several independently ready desktop sessions.
    // Resolve the execution anchor before claiming the at-most-once ledger: an
    // ambiguous target is definitely not dispatched and must not consume or
    // poison this execution generation. Portable/DeskServer keep returning
    // `None` here and use their anonymous single-worker adapter.
    // Resume routes can have a different reply socket or no socket at all.
    let session_connection_id = plan
        .desktop
        .as_ref()
        .map(|binding| binding.controller_connection_id.as_str())
        .or(session_connection_id);
    if let Some(anchor) = session_connection_id {
        let owner = ctx.upstreams.owner_of(anchor);
        if owner.as_ref().is_some_and(|owner| {
            Some(owner.identity.as_ref()) != ctx.file_recovery_authority.as_deref()
        }) {
            log::warn!("[edge-exec] dropping a command anchored to another upstream");
            return;
        }
        if ctx.worker_mgr.uses_session_targeting() && !owner.is_some_and(|owner| owner.active) {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::SessionUnavailable,
                        "agent session target unavailable",
                        true,
                        true,
                    ),
                },
            );
            return;
        }
    }
    let selected_session = match ctx.worker_mgr.resolve_session_target_for_connection(
        crate::daemon::session_target::SessionCapability::Agent,
        session_connection_id,
    ) {
        Ok(session) => session,
        Err(error) => {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(
                        AgentErrorKind::SessionUnavailable,
                        &format!("agent session target unavailable: {error}"),
                        true,
                        true,
                    ),
                },
            );
            return;
        }
    };

    let pty_capabilities = current_exec_pty_capabilities(&ctx.settings).await;
    if let Some(reason) = pty_dispatch_refusal(&plan, pty_capabilities) {
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            request_id,
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: agent_error(AgentErrorKind::UnsupportedCapability, reason, false, true),
            },
        );
        return;
    }

    // Claim this dispatch in the ledger before the worker can start anything.
    match admit_exec(ctx, &plan).await {
        ExecAdmission::Spawn => {}
        ExecAdmission::Replay(result) => {
            let outcome = serde_json::from_str::<AgentOutcome>(&result).unwrap_or_else(|e| {
                AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    &format!("stored result could not be read: {e}"),
                    false,
                    true,
                ))
            });
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::Executed { outcome },
            );
            return;
        }
        ExecAdmission::AcceptedOutcomeUnknown(reason) => {
            // `ExecutionStateUnknown` rather than a pre-dispatch variant: only the
            // pre-dispatch ones assert the change did not run, and this one cannot.
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::ExecutionStateUnknown { reason },
            );
            return;
        }
        ExecAdmission::Refused(reason) => {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::RejectedBeforeDispatch {
                    error: agent_error(AgentErrorKind::PermissionDenied, &reason, false, true),
                },
            );
            return;
        }
        ExecAdmission::AtCapacity(reason) => {
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::HostAtCapacity {
                    error: agent_error(AgentErrorKind::HostAtCapacity, &reason, true, true),
                },
            );
            return;
        }
    }

    let target = match ctx
        .worker_mgr
        .exec_worker_target_for_session(selected_session.as_ref())
        .await
    {
        Ok(target) => target,
        Err(reason) => {
            ctx.exec_capacity.release(&plan.execution_generation);
            if let Err(error) = ctx
                .exec_ledger
                .mark_terminal(
                    &plan.execution_generation,
                    crate::daemon::exec_ledger::Terminal::SpawnFailed(reason.clone()),
                )
                .await
            {
                log::error!("[exec-ledger] could not record unavailable original worker: {error}");
            }
            send_edge_execution_completed(
                ctx.connection_tx.as_ref(),
                request_id,
                EdgeExecDisposition::DispatchFailedBeforeWorker {
                    error: agent_error(AgentErrorKind::SessionUnavailable, &reason, true, true),
                },
            );
            return;
        }
    };

    let daemon_pty = cfg!(target_os = "linux") && plan.requires_root_pty_containment();
    if let Err(error) = ctx.exec_capacity.bind(
        &plan.execution_generation,
        crate::daemon::exec_capacity::ExecBinding {
            target: target.clone(),
            owner_connection_id: None,
            daemon_pty,
        },
    ) {
        ctx.exec_capacity.release(&plan.execution_generation);
        if let Err(ledger_error) = ctx
            .exec_ledger
            .mark_terminal(
                &plan.execution_generation,
                crate::daemon::exec_ledger::Terminal::SpawnFailed(error.clone()),
            )
            .await
        {
            log::error!(
                "[exec-ledger] could not record original target binding failure: {ledger_error}"
            );
        }
        send_edge_execution_completed(
            ctx.connection_tx.as_ref(),
            request_id,
            EdgeExecDisposition::DispatchFailedBeforeWorker {
                error: agent_error(AgentErrorKind::SessionUnavailable, &error, true, true),
            },
        );
        return;
    }

    // Register the in-flight correlation BEFORE sending so a fast worker reply
    // cannot race ahead of the marker.
    let connection = ctx
        .connection_tx
        .as_ref()
        .expect("edge command came from a signaling link")
        .clone();
    let worker = (!daemon_pty).then(|| crate::daemon::worker_manager::RetiredWorker {
        worker_key: target.worker_key.clone(),
        incarnation: target.source_incarnation,
    });
    ctx.edge_exec_pending.lock().unwrap().insert(
        request_id.to_string(),
        crate::daemon::signaling_proxy::EdgeExecRoute { connection, worker },
    );
    #[cfg(target_os = "linux")]
    if plan.requires_root_pty_containment() {
        let dispatch = dispatch_root_edge_exec_pty(
            ctx,
            request_id,
            plan,
            selected_session.as_ref(),
            &target,
            carrier_id,
            pty_capabilities,
        )
        .await;
        if let Err(error) = dispatch {
            // Only the taker of the correlation answers the central: a worker lost
            // between binding and this failure may already have been answered for.
            let Some(route) = crate::daemon::signaling_proxy::take_edge_exec_correlation(
                &ctx.edge_exec_pending,
                request_id,
            ) else {
                return;
            };
            match ctx
                .exec_ledger
                .mark_terminal(
                    request_id,
                    crate::daemon::exec_ledger::Terminal::SpawnFailed(error.clone()),
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => log::error!(
                    "[exec-ledger] root PTY pre-spawn failure could not settle {request_id}"
                ),
                Err(ledger_error) => log::error!(
                    "[exec-ledger] could not record root PTY pre-spawn failure {request_id}: {ledger_error}"
                ),
            }
            ctx.exec_capacity.release(request_id);
            send_edge_execution_completed(
                Some(&route.connection),
                request_id,
                EdgeExecDisposition::DispatchFailedBeforeWorker {
                    error: agent_error(
                        AgentErrorKind::SessionUnavailable,
                        &format!("root PTY unavailable: {error}"),
                        true,
                        true,
                    ),
                },
            );
        }
        return;
    }
    let dispatch = if let Some(binding) = plan.desktop.as_ref()
        && !desktop_action_allowed(ctx, binding).await
    {
        Err("original desktop session unavailable".to_string())
    } else if plan.io_mode.is_pty() {
        match (carrier_id, ctx.exec_pty_link.clone()) {
            (Some(stream_id), Some(link)) => {
                let payload = desk_ipc_protocol::message::ExecPtyStartPayload {
                    desktop_authority: ctx.file_recovery_authority.clone(),
                    request_id: request_id.to_string(),
                    connection_id: None,
                    exec_pty: pty_capabilities.exec_pty,
                    exec_pty_elevation: pty_capabilities.exec_pty_elevation,
                    stream_id: stream_id.clone(),
                    session_target_id: target.session_target_id.clone(),
                    registration_generation: target.registration_generation,
                    worker_incarnation: target.wire_worker_incarnation,
                    plan,
                    audit_source_request_id: Some(request_id.to_string()),
                    file_recovery: file_recovery.clone(),
                };
                match link.registry.bind(
                    link.link_id,
                    &payload,
                    target.worker_key.clone(),
                    target.source_incarnation,
                    link.outbound,
                ) {
                    Ok(()) => {
                        let sent = ctx
                            .worker_mgr
                            .send_to_exec_target(&target, ServiceToWorker::ExecPtyStart(payload))
                            .await;
                        if sent.is_err() {
                            link.registry.remove_stream(
                                &stream_id,
                                desk_agent_protocol::exec_pty::PtyCloseReason::SessionStale,
                            );
                        }
                        sent
                    }
                    Err(error) => Err(format!("PTY carrier binding failed: {error}")),
                }
            }
            (None, _) => Err("approved PTY execution has no live carrier".to_string()),
            (_, None) => Err("trusted central link has no PTY binary carrier".to_string()),
        }
    } else {
        let payload = ExecPlanPayload {
            desktop_authority: ctx.file_recovery_authority.clone(),
            request_id: request_id.to_string(),
            // No browser connection: an edge result is routed by `request_id`, not a
            // control-end connection id.
            connection_id: None,
            plan,
            audit_source_request_id: Some(request_id.to_string()),
            file_recovery,
            secrets,
        };
        // Queued inside the slot's critical section, so a switch-off that
        // released the slot first stops the command here, and one that comes
        // after finds it queued and cancels it.
        match ctx.worker_mgr.exec_target_sender(&target).await {
            Ok(sender) => ctx.exec_capacity.enqueue(request_id, || {
                sender
                    .send(ServiceToWorker::ExecPlan(payload))
                    .map_err(|error| {
                        format!("failed to send to original execution worker: {error}")
                    })
            }),
            Err(error) => Err(error),
        }
    };
    if let Err(e) = dispatch {
        // Only the taker of the correlation answers the central: a worker lost
        // between binding and this failure may already have been answered for.
        let Some(route) = crate::daemon::signaling_proxy::take_edge_exec_correlation(
            &ctx.edge_exec_pending,
            request_id,
        ) else {
            return;
        };
        // Nothing was started, so the slot is free again immediately.
        ctx.exec_capacity.release(request_id);
        if let Err(ledger_error) = ctx
            .exec_ledger
            .mark_terminal(
                request_id,
                crate::daemon::exec_ledger::Terminal::SpawnFailed(e.clone()),
            )
            .await
        {
            log::error!(
                "[exec-ledger] could not record pre-worker dispatch failure: {ledger_error}"
            );
        }
        send_edge_execution_completed(
            Some(&route.connection),
            request_id,
            EdgeExecDisposition::DispatchFailedBeforeWorker {
                error: agent_error(
                    AgentErrorKind::SessionUnavailable,
                    &format!("worker unavailable: {e}"),
                    true,
                    true,
                ),
            },
        );
    }
}

/// Enqueue the start before the PTY can finish. Only later heartbeats depend
/// on the task scheduler.
#[cfg(any(target_os = "linux", test))]
pub(super) fn start_root_pty_progress(
    ctx: &RouterContext,
    generation: &str,
    containment_identity: String,
    mut done: tokio::sync::watch::Receiver<bool>,
) {
    use crate::daemon::signaling_proxy::inbound::send_exec_lifecycle;
    use desk_agent_protocol::exec_lifecycle::ExecLifecycleEvent;
    send_exec_lifecycle(
        ctx,
        generation,
        None,
        ExecLifecycleEvent::Accepted {
            containment_identity: Some(containment_identity),
        },
    );
    let ctx = ctx.clone();
    let generation = generation.to_owned();
    tokio::spawn(async move {
        let began = std::time::Instant::now();
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    send_exec_lifecycle(
                        &ctx, &generation, None,
                        ExecLifecycleEvent::Heartbeat {
                            running_ms: began.elapsed().as_millis().min(u64::MAX as u128) as u64,
                        },
                    );
                }
                changed = done.changed() => {
                    if changed.is_err() || *done.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn dispatch_root_edge_exec_pty(
    ctx: &RouterContext,
    request_id: &str,
    plan: ExecPlan,
    selected_session: Option<&desk_ipc_protocol::message::SessionKey>,
    target: &crate::daemon::worker_manager::ExecWorkerTarget,
    carrier_id: Option<String>,
    capabilities: crate::worker::exec_pty::ExecPtyCapabilities,
) -> Result<(), String> {
    if !capabilities.exec_pty_elevation {
        return Err("interactive elevation runtime is not ready".into());
    }
    let session = selected_session.ok_or("root PTY requires a registered Linux session")?;
    if target.worker_key.as_ref().map(|key| &key.session) != Some(session) {
        return Err("root PTY session target changed before dispatch".into());
    }
    let registration = ctx
        .worker_mgr
        .session_shell_registration(session)
        .ok_or("root PTY session registration is no longer current")?;
    let session_registry = ctx
        .worker_mgr
        .session_shell_registry()
        .ok_or("root PTY session registry is unavailable")?;
    let stream_id = carrier_id
        .filter(|value| !value.is_empty())
        .ok_or("approved root PTY has no live carrier")?;
    let link = ctx
        .exec_pty_link
        .clone()
        .ok_or("trusted central link has no PTY binary carrier")?;
    let payload = desk_ipc_protocol::message::ExecPtyStartPayload {
        desktop_authority: ctx.file_recovery_authority.clone(),
        request_id: request_id.to_string(),
        connection_id: None,
        exec_pty: capabilities.exec_pty,
        exec_pty_elevation: capabilities.exec_pty_elevation,
        stream_id: stream_id.clone(),
        session_target_id: target.session_target_id.clone(),
        registration_generation: target.registration_generation,
        worker_incarnation: target.wire_worker_incarnation,
        plan,
        audit_source_request_id: Some(request_id.to_string()),
        file_recovery: None,
    };
    let (control_tx, control_rx) = tokio::sync::mpsc::channel(32);
    link.registry
        .bind_daemon(link.link_id, &payload, control_tx, link.outbound.clone())
        .map_err(|error| format!("PTY carrier binding failed: {error}"))?;

    let task_ctx = ctx.clone();
    let task_request_id = request_id.to_string();
    let carrier = link.registry.clone();
    tokio::spawn(async move {
        let mut started = false;
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let root = task_ctx
            .settings
            .read()
            .await
            .paths()
            .data_root()
            .to_owned();
        let writer_id = uuid::Uuid::new_v4().to_string();
        let admitted = tokio::task::spawn_blocking({
            let root = root.clone();
            let id = writer_id.clone();
            move || {
                crate::file_recovery_service::open_device_quota(&root)?
                    .lock()?
                    .enter_writer("daemon-root", &id, vec![], false)
            }
        })
        .await;
        let result = if matches!(admitted, Ok(Ok(()))) {
            let recorded_containment = Arc::new(std::sync::Mutex::new(None::<String>));
            let result = crate::daemon::linux_exec_pty::run_root_pty(
                payload.clone(),
                registration,
                session_registry,
                carrier.clone(),
                control_rx,
                Arc::clone(&task_ctx.exec_ledger),
                |containment_identity| {
                    started = true;
                    if let Ok(mut slot) = recorded_containment.lock() {
                        *slot = Some(containment_identity.clone());
                    }
                    let root_for_bind = root.clone();
                    let writer_for_bind = writer_id.clone();
                    let identity_for_bind = containment_identity.clone();
                    tokio::task::spawn_blocking(move || {
                        if let Err(error) =
                            crate::file_recovery_service::open_device_quota(&root_for_bind)
                                .and_then(|q| q.lock())
                                .and_then(|mut q| {
                                    q.set_writer_containment(
                                        "daemon-root",
                                        &writer_for_bind,
                                        identity_for_bind,
                                    )
                                })
                        {
                            log::warn!("root PTY writer containment binding failed: {error}");
                        }
                    });
                    start_root_pty_progress(
                        &task_ctx,
                        &task_request_id,
                        containment_identity,
                        done_rx,
                    );
                },
            )
            .await;
            if !started
                || matches!(&result,Ok(execution) if matches!(&execution.outcome,AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(output)) if !output.outcome_unknown()))
            {
                let retired = tokio::task::spawn_blocking(move || {
                    crate::file_recovery_service::open_device_quota(&root)?
                        .lock()?
                        .finish_writer("daemon-root", &writer_id)
                })
                .await;
                if !matches!(retired, Ok(Ok(_))) {
                    log::warn!("root PTY file writer settlement pending");
                }
            } else if let Some(identity) = recorded_containment.lock().ok().and_then(|g| g.clone())
            {
                // Keep the writer blocking overlapping restores until systemd
                // proves the containment scope has exited.
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        if crate::daemon::linux_exec_pty::is_containment_exited(&identity).await {
                            let root_for_finish = root.clone();
                            let writer_for_finish = writer_id.clone();
                            let retired = tokio::task::spawn_blocking(move || {
                                crate::file_recovery_service::open_device_quota(&root_for_finish)?
                                    .lock()?
                                    .finish_writer("daemon-root", &writer_for_finish)
                            })
                            .await;
                            if !matches!(retired, Ok(Ok(_))) {
                                log::warn!("root PTY deferred writer settlement pending");
                            }
                            break;
                        }
                    }
                });
            }
            result
        } else {
            Err("root PTY writer registration unavailable".into())
        };
        done_tx.send_replace(true);

        let (outcome, spawn_failure) = match result {
            Ok(execution) => (execution.outcome, None),
            Err(error) => {
                carrier.remove_stream(
                    &stream_id,
                    desk_agent_protocol::exec_pty::PtyCloseReason::InternalError,
                );
                let outcome = AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    &format!("root PTY execution failed: {error}"),
                    false,
                    true,
                ));
                let spawn_failure = (!started).then_some(error);
                (outcome, spawn_failure)
            }
        };
        let terminal = match spawn_failure {
            Some(reason) => crate::daemon::exec_ledger::Terminal::SpawnFailed(reason),
            None => crate::daemon::exec_ledger::Terminal::Completed(
                serde_json::to_string(&outcome).unwrap_or_else(|_| "null".into()),
            ),
        };
        if let Err(error) = task_ctx
            .exec_ledger
            .mark_terminal(&task_request_id, terminal)
            .await
        {
            log::error!(
                "[exec-ledger] could not record root PTY result {}: {error}",
                task_request_id
            );
        }
        task_ctx.exec_capacity.release(&task_request_id);
        let (success, summary, redactions) = match &outcome {
            AgentOutcome::Ok(desk_agent_protocol::OperationOutput::Exec(output)) => (
                output.succeeded(),
                output.audit_summary(),
                output.redactions.len() as i32,
            ),
            AgentOutcome::Ok(_) => (true, "ok".to_string(), 0),
            AgentOutcome::Err(error) => (false, format!("{:?}", error.kind), 0),
        };
        task_ctx
            .audit
            .record(
                desk_agent_protocol::audit::AuditEvent::command_completed(
                    uuid::Uuid::new_v4().to_string(),
                    desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
                    &payload.plan.exec_request_id.0,
                    success,
                    summary,
                    redactions,
                    0,
                )
                .with_task_id(Some(&task_request_id)),
            )
            .await;
        let route = crate::daemon::signaling_proxy::take_edge_exec_correlation(
            &task_ctx.edge_exec_pending,
            &task_request_id,
        );
        send_edge_execution_completed(
            route.as_ref().map(|route| &route.connection),
            &task_request_id,
            EdgeExecDisposition::Executed { outcome },
        );
    });
    Ok(())
}

/// Assemble the authoritative [`AgentEnvelope`] from a parsed control-end
/// operation by injecting every trusted field server-side. Pure so the
/// trusted-field-injection invariant is unit-testable.
pub(super) fn build_agent_envelope(
    request_id: &str,
    operation: AgentOperation,
    reason: Option<String>,
    scope: AgentScope,
) -> AgentEnvelope {
    AgentEnvelope {
        protocol_version: ProtocolVersion::default(),
        // Server-owned: the control end's value (if any) is replaced.
        request_id: RequestId(request_id.to_string()),
        parent_task_id: None,
        // Single-machine local target. `device_id` empty until a device
        // registry assigns one; never self-reported by the control end.
        target: TargetRef::default(),
        actor: server_actor(),
        // No model caller yet (no orchestrator); a human operator
        // drove this directly.
        caller: CallerRef {
            caller_type: CallerType::Human,
            model_provider: None,
            model_name: None,
            adapter: None,
        },
        scope,
        operation,
        audit: desk_agent_protocol::AuditMeta {
            approval_id: None,
            reason,
        },
    }
}

/// Route a control-end `InvokeAgentCapability`: two-phase parse → capability
/// derivation → authorization → trusted-field stamp → typed worker IPC.
pub(super) async fn handle_invoke_agent_capability_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    if !ctx.settings.read().await.ai_agent.enabled {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::UnsupportedCapability,
                "AI Agent is disabled on this device",
                false,
                true,
            ),
        );
        return Ok(());
    }
    // The AI read collectors expose host data beyond the remote view, so what
    // may leave this host is gated locally by the fail-closed collection policy
    // (`allow_logs` / `allow_screen`) and centrally by the authorization scope
    // below. Provider credentials live on the central brain, so there is no local
    // "gateway configured" gate here: an `InvokeAgentCapability` arrives already
    // authorized from the central link (or, off it, runs under the local read
    // scope).
    let Some(raw) = model.get_raw_data().as_ref() else {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::InvalidInput,
                "missing InvokeAgentCapability body",
                false,
                true,
            ),
        );
        return Ok(());
    };

    // Reject unknown kinds gracefully before typed parsing.
    if let Err(e) = validate_invoke_agent_capability_kinds(raw) {
        emit_agent_error(ctx, model, e);
        return Ok(());
    }

    // Kinds are known → typed parse is safe.
    let request_data = match model.get_data::<AgentRequestData>() {
        Ok(d) => d,
        Err(e) => {
            emit_agent_error(
                ctx,
                model,
                agent_error(
                    AgentErrorKind::InvalidInput,
                    &format!("bad InvokeAgentCapability payload: {e}"),
                    false,
                    true,
                ),
            );
            return Ok(());
        }
    };

    // The `InvokeAgentCapability(600)` plane is **read-only, permanently**. Exec must go
    // through the `ConfirmExec` → `ResolveExec` confirm flow (which classifies,
    // requires explicit approval, and ships a sealed `ExecPlan`); it can never
    // ride the raw capability path, even once execution is wired up. Reject it
    // explicitly here regardless of the command switch or prior approvals.
    if matches!(request_data.operation.input, OperationInput::Exec(_)) {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::UnsupportedCapability,
                "exec is not available on the agent-request plane; use the confirm-execution flow",
                false,
                true,
            ),
        );
        return Ok(());
    }

    // Capability is derived from the input (single source of truth). Exec is
    // already rejected above, so a `None` here is an unexpected non-exec input.
    let Some(capability) = request_data.operation.input.capability() else {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::UnsupportedCapability,
                "unsupported operation",
                false,
                true,
            ),
        );
        return Ok(());
    };

    // Authorize against the server-computed scope. On the manager link the
    // injected policy decision replaces the local default read scope (central
    // PDP); without it (single-machine / remote-signaling) the local read scope
    // applies.
    let scope = match &ctx.inbound_authz {
        Some(authz) => authz.scope.clone(),
        None => default_read_scope(),
    };
    if !authorize(capability, &scope.granted) {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::PermissionDenied,
                "capability not granted",
                false,
                false,
            ),
        );
        return Ok(());
    }

    if let OperationInput::ReadContext(input) = &request_data.operation.input
        && let desk_agent_protocol::ContextKind::DesktopUiInspect(params) = &input.kind
        && (params.wait.is_some() || !params.retirement_candidates.is_empty())
    {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::UnsupportedCapability,
                "conditional waits and lifecycle checks require the AI Agent read route",
                false,
                true,
            ),
        );
        return Ok(());
    }
    let policy = ctx.settings.read().await.collection_policy;
    if let Err(error) =
        crate::agent_adapter::remote_read::check_collection_policy(capability, &policy)
    {
        emit_agent_error(ctx, model, error);
        return Ok(());
    }

    // Stamp trusted fields and forward to the worker.
    let envelope = build_agent_envelope(
        &model.request_id,
        request_data.operation,
        request_data.reason,
        scope,
    );
    let envelope = match envelope.try_into() {
        Ok(envelope) => envelope,
        Err(_) => {
            emit_agent_error(
                ctx,
                model,
                agent_error(
                    AgentErrorKind::InvalidInput,
                    "mutation cannot enter the read-only agent capability lane",
                    false,
                    false,
                ),
            );
            return Ok(());
        }
    };
    let payload = AgentRequestPayload {
        ui_ancestors: ctx.settings.read().await.system.ui_ancestors(),
        request_id: model.request_id.clone(),
        connection_id: model.from_connection_id.clone(),
        envelope,
    };
    let Some(connection_id) = model.from_connection_id.as_deref() else {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::TargetOffline,
                "AI Agent request has no selected desktop session",
                false,
                true,
            ),
        );
        return Ok(());
    };
    if let Err(e) = ctx
        .worker_mgr
        .send_to_connection_worker(
            connection_id,
            ServiceToWorker::InvokeAgentCapability(payload),
        )
        .await
    {
        emit_agent_error(
            ctx,
            model,
            agent_error(
                AgentErrorKind::TargetOffline,
                &format!("worker unavailable: {e}"),
                true,
                true,
            ),
        );
    }
    Ok(())
}

/// Dispatch one immutable Computer Use mutation after re-validating the
/// central authorization wrapper. This lane is deliberately separate
/// from `InvokeAgentCapability`, whose wire type cannot represent mutation.
pub(super) async fn handle_computer_action_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_agent_protocol::computer_use::SealedComputerActionPlan;
    use desk_ipc_protocol::message::ComputerActionPlanPayload;

    let reject = |ctx: &RouterContext, model: &SignalingModel, message: String| {
        emit_computer_action_rejected(ctx, model, &message);
    };
    let ui_readback = {
        let settings = ctx.settings.read().await;
        if !settings.ai_agent.enabled {
            reject(ctx, model, "AI Agent is disabled on this device".into());
            return Ok(());
        }
        settings.system.ui_readback()
    };
    let Some(authz) = ctx.inbound_authz.as_ref() else {
        reject(
            ctx,
            model,
            "Computer Action authorization is missing".into(),
        );
        return Ok(());
    };
    let plan = match model.get_data::<SealedComputerActionPlan>() {
        Ok(plan) => plan,
        Err(error) => {
            reject(
                ctx,
                model,
                format!("invalid sealed Computer Action plan: {error}"),
            );
            return Ok(());
        }
    };
    if let Err(error) = plan.validate() {
        reject(
            ctx,
            model,
            format!("invalid sealed Computer Action plan: {error}"),
        );
        return Ok(());
    }
    let actor_matches = authz
        .actor
        .user_id
        .is_some_and(|actor| actor.to_string() == plan.approved_actor_id);
    let capabilities_match = plan.actions.iter().all(|step| {
        authz
            .scope
            .granted
            .contains(&step.action.required_capability())
    });
    let expiry_valid = desk_utils::datetime::parse_rfc3339(&plan.expires_at)
        .is_ok_and(|expiry| expiry > jiff::Timestamp::now());
    let turn_matches = plan
        .turn_scope
        .as_ref()
        .is_none_or(|scope| authz.session_id.as_deref() == Some(scope.conversation_id.as_str()));
    if !turn_matches
        || model.request_id != plan.execution_generation
        || plan.device_id != authz.audience
        || !actor_matches
        || !capabilities_match
        || !expiry_valid
    {
        reject(
            ctx,
            model,
            "sealed Computer Action binding or expiry check failed".into(),
        );
        return Ok(());
    }
    let desktop = plan
        .turn_scope
        .as_ref()
        .and_then(|scope| scope.desktop.as_ref());
    if let Some(binding) = desktop
        && (authz.session_id.as_ref() != Some(&binding.conversation_id)
            || !desktop_action_allowed(ctx, binding).await)
    {
        reject(ctx, model, "original desktop session unavailable".into());
        return Ok(());
    }
    if model.from_connection_id.is_none() {
        use desk_agent_protocol::computer_use::{
            ComputerActionCompleted, ComputerActionResultClass,
        };
        let Some(connection) = &ctx.connection_tx else {
            return Ok(());
        };
        let lost = ComputerActionCompleted {
            work_id: plan.work_id.clone(),
            action_request_id: plan.action_request_id.clone(),
            execution_generation: plan.execution_generation.clone(),
            result: ComputerActionResultClass::OutcomeUnknown,
            facts: Vec::new(),
            message: Some("the worker running the Computer Action exited".into()),
            output: None,
        };
        let frame = SignalingModel::new(
            &model.request_id,
            SignalingType::ComputerActionCompleted,
            None,
            None,
            Some(serde_json::to_value(lost).expect("Computer Action completion")),
            None,
        );
        if !ctx.worker_mgr.reply_routes().occupy(
            &model.request_id,
            connection,
            serde_json::to_string(&frame).expect("worker loss reply"),
        ) {
            emit_error_response(
                ctx,
                model,
                DeskErrorCode::INVALID_STATE,
                "Computer Action generation is already running",
            );
            return Ok(());
        }
    }
    let file_recovery = file_recovery_context(ctx, authz);
    let payload = ComputerActionPlanPayload {
        ui_readback,
        turn_authority: ctx.file_recovery_authority.clone(),
        file_recovery,
        request_id: model.request_id.clone(),
        connection_id: model.from_connection_id.clone(),
        plan,
    };
    if let Err(error) = ctx
        .worker_mgr
        .send_central_or_connection_worker(
            model.from_connection_id.as_deref(),
            ServiceToWorker::ComputerActionPlan(payload),
        )
        .await
    {
        if model.from_connection_id.is_none() {
            ctx.worker_mgr.reply_routes().take(&model.request_id);
        }
        emit_computer_action_rejected(
            ctx,
            model,
            "Computer Action worker unavailable or desktop session not selected",
        );
        log::debug!("Computer Action worker handoff rejected: {error}");
    }
    Ok(())
}

/// Receive one authorized `StageComputerActionPayload` chunk from a central host and forward
/// it to the session worker for bounded reassembly & digest verification.
pub(super) async fn handle_stage_computer_action_payload_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_agent_protocol::Capability;
    use desk_agent_protocol::computer_use::{
        ComputerActionPayloadStaged, StageComputerActionPayload,
    };
    use desk_ipc_protocol::message::StageComputerActionPayloadIpc;

    if !ctx.settings.read().await.ai_agent.enabled {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "AI Agent is disabled on this device",
        );
        return Ok(());
    }
    let Some(authz) = ctx.inbound_authz.as_ref() else {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::PERMISSION_ERROR,
            "Computer Action staging authorization is missing",
        );
        return Ok(());
    };
    if model.from_connection_id.is_some()
        || model.request_id != authz.request_id
        || !authz
            .scope
            .granted
            .contains(&Capability::SkillMaterializeBundleConfirmed)
        || authz
            .validate(
                &model.request_id,
                &authz.audience,
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            )
            .is_err()
    {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::PERMISSION_ERROR,
            "Computer Action staging authorization is invalid",
        );
        return Ok(());
    }
    let Ok(staged) = model.get_data::<StageComputerActionPayload>() else {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::INVALID_PARAMS,
            "invalid StageComputerActionPayload payload",
        );
        return Ok(());
    };
    if staged.validate().is_err() {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::INVALID_PARAMS,
            "StageComputerActionPayload failed protocol bounds",
        );
        return Ok(());
    }
    let lost = SignalingModel::error(
        &model.request_id,
        SignalingType::ComputerActionPayloadStaged,
        None,
        None,
        DeskErrorCode::FEATURE_UNAVAILABLE,
        "Computer Action worker unavailable during staging",
    )
    .expect("staging worker loss reply");
    let _lost_shape: Option<ComputerActionPayloadStaged> = None;
    let Some(dispatch_id) =
        register_central_reply(ctx, model, SignalingType::ComputerActionPayloadStaged, lost)
    else {
        return Ok(());
    };
    let payload = StageComputerActionPayloadIpc {
        request_id: dispatch_id.clone(),
        connection_id: None,
        payload: staged,
    };
    if ctx
        .worker_mgr
        .send_central_or_connection_worker(
            None,
            ServiceToWorker::StageComputerActionPayload(payload),
        )
        .await
        .is_err()
    {
        ctx.worker_mgr.reply_routes().take(&dispatch_id);
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "Computer Action worker is unavailable or ambiguous for staging",
        );
    }
    Ok(())
}

/// A central stop request cannot grant a new action or infer a completed effect.
/// The worker compares the stamped actor and full identity with its original lease.
pub(super) async fn handle_computer_action_cancel_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    use desk_agent_protocol::computer_use::ComputerActionCancel;
    use desk_ipc_protocol::message::ComputerActionCancelPayload;

    let reject = || {
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::PERMISSION_ERROR,
            "Computer Action stop authorization or binding is invalid",
        )
    };
    let Some(authz) = ctx.inbound_authz.as_ref() else {
        reject();
        return Ok(());
    };
    let Some(actor) = authz.actor.user_id.filter(|actor| *actor > 0) else {
        reject();
        return Ok(());
    };
    if authz.request_id != model.request_id
        || authz
            .validate(
                &model.request_id,
                &authz.audience,
                &desk_utils::datetime::rfc3339(jiff::Timestamp::now()),
            )
            .is_err()
    {
        reject();
        return Ok(());
    }
    let Ok(cancel) = model.get_data::<ComputerActionCancel>() else {
        reject();
        return Ok(());
    };
    if [
        &cancel.work_id,
        &cancel.action_request_id,
        &cancel.execution_generation,
    ]
    .iter()
    .any(|value| value.trim().is_empty() || value.len() > 512)
        || cancel.reason.len() > 512
    {
        reject();
        return Ok(());
    }
    let dispatch_id = if model.from_connection_id.is_none() {
        use desk_agent_protocol::computer_use::{
            ComputerActionPhase, ComputerActionResultClass, ComputerActionStateReport,
        };
        let lost = ComputerActionStateReport {
            work_id: cancel.work_id.clone(),
            action_request_id: cancel.action_request_id.clone(),
            execution_generation: cancel.execution_generation.clone(),
            phase: ComputerActionPhase::OutcomeUnknown,
            result: Some(ComputerActionResultClass::OutcomeUnknown),
        };
        let kind = SignalingType::ComputerActionStateReported;
        let frame = SignalingModel::new(
            &model.request_id,
            kind,
            None,
            None,
            Some(serde_json::to_value(lost).expect("Computer Action state")),
            None,
        );
        let Some(id) = register_central_reply(ctx, model, kind, frame) else {
            return Ok(());
        };
        id
    } else {
        model.request_id.clone()
    };
    let payload = ComputerActionCancelPayload {
        request_id: dispatch_id.clone(),
        connection_id: model.from_connection_id.clone(),
        approved_actor_id: actor.to_string(),
        cancel,
    };
    if ctx
        .worker_mgr
        .send_central_or_connection_worker(
            model.from_connection_id.as_deref(),
            ServiceToWorker::ComputerActionCancel(payload),
        )
        .await
        .is_err()
    {
        if model.from_connection_id.is_none() {
            ctx.worker_mgr.reply_routes().take(&dispatch_id);
        }
        emit_error_response(
            ctx,
            model,
            DeskErrorCode::FEATURE_UNAVAILABLE,
            "Computer Action stop target worker is unavailable or ambiguous",
        );
    }
    Ok(())
}

/// A rejection inside the action handler is a request-specific completion,
/// not an uncorrelated protocol Error. No worker has accepted the action.
fn emit_computer_action_rejected(ctx: &RouterContext, model: &SignalingModel, message: &str) {
    use desk_agent_protocol::computer_use::{
        ComputerActionCompleted, ComputerActionResultClass, SealedComputerActionPlan,
    };
    let reply = match model.get_data::<SealedComputerActionPlan>() {
        Ok(plan) => SignalingModel::success_response(
            &model.request_id,
            SignalingType::ComputerActionCompleted,
            None,
            model.from_connection_id.clone(),
            Some(&ComputerActionCompleted {
                work_id: plan.work_id,
                action_request_id: plan.action_request_id,
                execution_generation: plan.execution_generation,
                result: ComputerActionResultClass::DefinitelyNotStarted,
                facts: vec![],
                message: Some(message.to_string()),
                output: None,
            }),
        ),
        Err(_) => SignalingModel::error(
            &model.request_id,
            SignalingType::ComputerActionCompleted,
            None,
            model.from_connection_id.clone(),
            DeskErrorCode::PERMISSION_ERROR,
            "Invalid sealed Computer Action plan",
        ),
    };
    if let Ok(reply) = reply {
        ctx.reply(&reply);
    }
}
