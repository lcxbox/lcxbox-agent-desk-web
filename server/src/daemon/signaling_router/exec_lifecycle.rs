use super::*;

/// Route a control-end `ConfirmExec`: gate → classify → (on an executable
/// classification permitted by the current mode) park an immutable plan draft
/// and stream an `ExecPreview` with the minted `exec_request_id`; otherwise
/// stream a non-executable preview. Never executes — that needs an explicit
/// `ResolveExec(Approve)`.
pub(super) async fn handle_confirm_exec_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let to = model.from_connection_id.clone();
    let request_id = model.request_id.clone();

    let data = match model.get_data::<ConfirmExecData>() {
        Ok(d) => d,
        Err(e) => {
            // A malformed payload still has to leave a trace. The manager records
            // its own authorization of this frame, so a rejection that reported
            // nothing would read as a dispatch the host never acknowledged. This
            // is a protocol error rather than a capability decision — no capability
            // has been determined yet — so it is a task failure. The parser's
            // message may echo payload fragments and is deliberately not stored;
            // only the error kind is.
            ctx.audit
                .record(AuditEvent::task_failed_for_request(
                    new_audit_event_id(),
                    audit_now(),
                    &request_id,
                    &agent_error(
                        AgentErrorKind::InvalidInput,
                        "bad ConfirmExec payload",
                        false,
                        true,
                    ),
                ))
                .await;
            send_exec_preview(
                ctx,
                &request_id,
                to,
                non_executable_preview(
                    String::new(),
                    String::new(),
                    None,
                    0,
                    desk_agent_protocol::RiskLevel::High,
                    Some(format!("bad ConfirmExec payload: {e}")),
                ),
            );
            return Ok(());
        }
    };

    // The operation must be an exec; a read operation is a protocol error.
    let OperationInput::Exec(mut exec_input) = data.operation.input else {
        // Recorded for the same reason as the parse failure above: a protocol
        // error, not a capability decision.
        ctx.audit
            .record(AuditEvent::task_failed_for_request(
                new_audit_event_id(),
                audit_now(),
                &request_id,
                &agent_error(
                    AgentErrorKind::InvalidInput,
                    "ConfirmExec requires an exec operation",
                    false,
                    true,
                ),
            ))
            .await;
        send_exec_preview(
            ctx,
            &request_id,
            to,
            non_executable_preview(
                String::new(),
                String::new(),
                None,
                0,
                desk_agent_protocol::RiskLevel::High,
                Some("ConfirmExec requires an exec operation".to_string()),
            ),
        );
        return Ok(());
    };

    // Snapshot roots and the sandbox mode are resolved by the trusted central
    // for AI commands only; a control end can supply neither.
    let refusal = if !exec_input.snapshot_roots.is_empty() {
        Some("ConfirmExec must not carry snapshot roots")
    } else if exec_input.sandbox_mode != desk_agent_protocol::exec::ExecSandboxMode::Unrestricted {
        Some("ConfirmExec must run unrestricted")
    } else if !exec_input.run_mode.is_foreground() {
        // A background task is tracked by an AI conversation's durable task
        // record, which a browser-confirmed command does not have.
        Some("ConfirmExec must run in the foreground")
    } else {
        None
    };
    if let Some(refusal) = refusal {
        ctx.audit
            .record(AuditEvent::task_failed_for_request(
                new_audit_event_id(),
                audit_now(),
                &request_id,
                &agent_error(AgentErrorKind::InvalidInput, refusal, false, true),
            ))
            .await;
        send_exec_preview(
            ctx,
            &request_id,
            to,
            non_executable_preview(
                exec_shell_label(&exec_input),
                exec_input.command.clone(),
                exec_input.cwd.clone(),
                0,
                desk_agent_protocol::RiskLevel::High,
                Some(refusal.to_string()),
            ),
        );
        return Ok(());
    }

    let (local_enabled, local_runtime_ms) = {
        let settings = ctx.settings.read().await;
        (
            settings.ai_policy.exec_enabled,
            settings
                .ai_policy
                .max_command_runtime_seconds()
                .saturating_mul(1_000),
        )
    };
    desk_diagnose_core::exec_tools::apply_exec_runtime_ceiling(&mut exec_input, local_runtime_ms);

    let shell = exec_shell_label(&exec_input);
    let command = exec_input.command.clone();
    let cwd = exec_input.cwd.clone();
    let limits = crate::exec::ExecLimits::clamped(&exec_input);

    // Gate: confirmed execution is unavailable in ServiceDaemon mode.
    if !ctx.exec_supported {
        // Unlike the two protocol errors above, this is a genuine capability
        // refusal: the request was well-formed and the host is declining the
        // capability outright. The risk is unknown here — classification has not
        // run — so the ceiling is recorded rather than a computed value.
        ctx.audit
            .record(AuditEvent::capability_denied(
                new_audit_event_id(),
                audit_now(),
                &request_id,
                risk_str(desk_agent_protocol::RiskLevel::High),
                "exec unsupported in this startup mode".to_string(),
            ))
            .await;
        send_exec_preview(
            ctx,
            &request_id,
            to,
            non_executable_preview(
                shell,
                command,
                cwd,
                limits.timeout_ms,
                desk_agent_protocol::RiskLevel::High,
                Some("unsupported in this startup mode".to_string()),
            ),
        );
        return Ok(());
    }

    // Confirmed execution needs the device's command switch on and, on a
    // central link, a central authorization that grants commands. Provider
    // credentials live on the central brain, so there is no local "gateway
    // configured" gate here.
    let central_allows_commands = ctx.inbound_authz.as_ref().is_none_or(|authz| {
        authz
            .scope
            .granted
            .contains(&desk_agent_protocol::Capability::CommandRunConfirmed)
    });
    let commands_allowed = local_enabled && central_allows_commands;

    // Classify against the built-in baseline unioned with the operator
    // templates synced from the manager (empty on single-machine links), using
    // the effective blocklist (built-in floor on single-machine / unsynced links,
    // the manager's built-in-minus-disabled ∪ custom set on a manager link).
    let operator_templates = ctx.command_templates.snapshot();
    let effective_blocklist = ctx.command_blocklist.snapshot();
    let admission_policy = ctx
        .inbound_authz
        .as_ref()
        .map(|authz| authz.exec_admission_policy)
        .unwrap_or_default();
    let outcome = crate::exec::classify_command_with_policy(
        &exec_input,
        &operator_templates,
        &effective_blocklist,
        admission_policy,
    );
    let classification = outcome.classification;

    // Central PDP risk ceiling (manager link): refuse a command whose classified
    // risk exceeds the policy's `max_risk`, whatever the command switches.
    if let Some(authz) = &ctx.inbound_authz
        && classification.risk > authz.max_risk
    {
        ctx.audit
            .record(AuditEvent::capability_denied(
                new_audit_event_id(),
                audit_now(),
                &request_id,
                risk_str(classification.risk),
                classification.impact.clone(),
            ))
            .await;
        send_exec_preview(
            ctx,
            &request_id,
            to,
            non_executable_preview(
                shell,
                command,
                cwd,
                limits.timeout_ms,
                classification.risk,
                Some("blocked by policy max_risk".to_string()),
            ),
        );
        return Ok(());
    }

    // Central PDP capability gate (manager link): the command's required exec
    // capability — the `shell.exec.readonly` vs `shell.exec.confirmed` split
    // decided by the server-side classification — must be in the policy-granted
    // scope. This mirrors the InvokeAgentCapability read path: a policy that grants only
    // `shell.exec.readonly` must not run a mutating command even when the mode
    // and `max_risk` would otherwise allow it. Without a manager authorization
    // (single-machine / remote-signaling) the local mode / template gating is
    // the authority, so the check is skipped.
    if let Some(authz) = &ctx.inbound_authz
        && let Some(required) = OperationInput::required_capability(&classification)
        && !authorize(required, &authz.scope.granted)
    {
        ctx.audit
            .record(AuditEvent::capability_denied(
                new_audit_event_id(),
                audit_now(),
                &request_id,
                risk_str(classification.risk),
                classification.impact.clone(),
            ))
            .await;
        send_exec_preview(
            ctx,
            &request_id,
            to,
            non_executable_preview(
                shell,
                command,
                cwd,
                limits.timeout_ms,
                classification.risk,
                Some("blocked by policy scope".to_string()),
            ),
        );
        return Ok(());
    }

    // Decide executability from the classification and the command switches.
    let mode_note = match classification.decision {
        ExecDecision::Blocked => {
            ctx.audit
                .record(AuditEvent::capability_denied(
                    new_audit_event_id(),
                    audit_now(),
                    &request_id,
                    risk_str(classification.risk),
                    classification.impact.clone(),
                ))
                .await;
            send_exec_preview(
                ctx,
                &request_id,
                to,
                non_executable_preview(
                    shell,
                    command,
                    cwd,
                    limits.timeout_ms,
                    classification.risk,
                    Some(classification.impact),
                ),
            );
            return Ok(());
        }
        ExecDecision::NotExecutable => {
            Some("command does not match a safe template; run it manually instead".to_string())
        }
        ExecDecision::ConfirmRequired if !commands_allowed => {
            Some("AI command execution is disabled on this device".to_string())
        }
        // This browser path always asks the owner to confirm.
        ExecDecision::ConfirmRequired => None, // executable
    };

    // Executable iff the classification is ConfirmRequired, the switches allow
    // it (no `mode_note` was produced) and a draft was rendered.
    if mode_note.is_none()
        && classification.decision == ExecDecision::ConfirmRequired
        && let Some(draft) = outcome.draft
    {
        let capability = OperationInput::required_capability(&classification).map(|c| c.as_str());
        let risk = classification.risk;
        let execution_basis = draft.execution_basis;
        let io_mode = draft.io_mode;

        // On a manager link the ConfirmExec frame request_id is the PDP's
        // authorization-ledger key; carry it through the whole exec lifecycle so
        // every audit event (here and on the later ResolveExec / worker-result
        // paths) can be attributed to the real operator. Single-machine /
        // remote-signaling links have no ledger, so this stays None and the
        // audit `task_id` is unchanged.
        let audit_source = ctx.inbound_authz.as_ref().map(|_| request_id.clone());

        let connection_id = model.from_connection_id.clone();

        // Park and prompt.
        let exec_request_id = ctx.exec_approvals.insert(
            exec_input,
            admission_policy,
            central_allows_commands,
            draft,
            classification.clone(),
            connection_id,
            audit_source.clone(),
        );
        ctx.audit
            .record(
                AuditEvent::capability_requested(
                    new_audit_event_id(),
                    audit_now(),
                    &exec_request_id.0,
                    capability,
                    risk_str(risk),
                    classification.impact.clone(),
                )
                .with_task_id(audit_source.as_deref()),
            )
            .await;
        let preview = ExecPreview {
            exec_request_id: Some(exec_request_id),
            shell,
            command,
            cwd,
            approval_timeout_ms: super::super::exec_approval::TTL.as_millis() as u64,
            timeout_ms: limits.timeout_ms,
            risk: classification.risk,
            io_mode,
            requires_live_carrier: io_mode.is_pty(),
            execution_basis,
            requires_confirmation: true,
            executable: true,
            blocked_reason: None,
            snapshot: None,
        };
        send_exec_preview(ctx, &request_id, to, preview);
        return Ok(());
    }

    // Not executable under the current mode / classification.
    ctx.audit
        .record(AuditEvent::capability_denied(
            new_audit_event_id(),
            audit_now(),
            &request_id,
            risk_str(classification.risk),
            mode_note
                .clone()
                .unwrap_or_else(|| classification.impact.clone()),
        ))
        .await;
    send_exec_preview(
        ctx,
        &request_id,
        to,
        non_executable_preview(
            shell,
            command,
            cwd,
            limits.timeout_ms,
            classification.risk,
            mode_note,
        ),
    );
    Ok(())
}

/// Route a control-end `ResolveExec`: consume the pending approval (once) and,
/// on approve, seal the stored draft into an `ExecPlan` and dispatch it. Reject
/// just consumes the pending and ends. A missing / expired / already-consumed id
/// on approve returns an error `ExecutionCompleted`.
/// Handle an `ExecControl(623)`: stop an execution, or report on one.
///
/// Both actions answer with the same `ExecStateReply(624)` built from the durable
/// ledger. The ledger is asked *after* a cancel has been passed to the worker so
/// the reply reflects the request, and a generation the worker is not running is
/// not an error — it has very likely just finished, and the ledger says so.
pub(super) async fn handle_exec_control_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let request_id = model.request_id.clone();
    let to = model.from_connection_id.clone();

    let payload = match model.get_data::<ExecControlPayload>() {
        Ok(d) => d,
        Err(e) => {
            log::warn!("[router] bad ExecControl payload: {e} (request_id={request_id})");
            return Ok(());
        }
    };
    let generation = payload.execution_generation.clone();

    if let ExecControlAction::ReadOutput { max_bytes } = payload.action {
        // Waiting for the worker must not hold up this connection's other
        // frames, so the read answers from a task of its own.
        let ctx = ctx.clone();
        tokio::spawn(async move {
            read_exec_output(&ctx, &request_id, to, &generation, max_bytes).await;
        });
        return Ok(());
    }

    if let ExecControlAction::Cancel { requested_by } = &payload.action {
        log::info!(
            "[router] exec cancel requested: generation={generation} by={requested_by} \
             (request_id={request_id})"
        );
        // Best-effort by design: the worker may be gone, or the command may
        // have just finished. Either way the ledger below reports what is
        // actually true, rather than this send's success standing in for it.
        let result = match ctx
            .exec_capacity
            .binding_for_owner(&generation, to.as_deref())
        {
            Some(binding) if binding.daemon_pty => match ctx.exec_pty_link.as_ref() {
                Some(link) => link
                    .registry
                    .cancel_daemon_execution(link.link_id, &generation, &binding.target)
                    .map_err(|error| format!("original daemon PTY stop unavailable: {error}")),
                None => Err("original daemon PTY carrier is no longer current".into()),
            },
            Some(binding) => {
                ctx.worker_mgr
                    .send_to_exec_target(
                        &binding.target,
                        ServiceToWorker::ExecCancel(ExecCancelPayload {
                            execution_generation: generation.clone(),
                        }),
                    )
                    .await
            }
            None => {
                Err("exec cancel has no original destination for this controlling channel".into())
            }
        };
        if let Err(e) = result {
            log::warn!("[router] could not pass the cancel to the worker: {e}");
        }
        // `requested_by` is a wire hint only; the audit pipeline stamps the
        // authenticated actor, so a control end cannot name someone else as the
        // one who stopped a command.
        ctx.audit
            .record(AuditEvent::command_cancel_requested(
                new_audit_event_id(),
                audit_now(),
                &generation,
            ))
            .await;
    }

    let reply = match ctx.exec_ledger.describe(&generation).await {
        Ok(reply) => reply,
        Err(e) => {
            log::warn!("[router] could not read the exec ledger: {e} (generation={generation})");
            return Ok(());
        }
    };

    send_notification(
        ctx,
        &request_id,
        SignalingType::ExecutionStateReported,
        to,
        &reply,
        "ExecStateReply",
    );
    Ok(())
}

/// Answer a `ReadOutput`: the ledger's state plus, while the execution still
/// holds its slot on this host, the redacted tail from the worker running it.
/// The answer follows the asking browser or the original central connection.
/// Only the requested tail is returned, even if the command has since finished.
async fn read_exec_output(
    ctx: &RouterContext,
    request_id: &str,
    to: Option<String>,
    generation: &str,
    max_bytes: u32,
) {
    let output_tail = match ctx
        .exec_capacity
        .binding_for_owner(generation, to.as_deref())
        .filter(|binding| !binding.daemon_pty)
    {
        Some(binding) => {
            let (read_id, reply) = ctx.exec_output_reads.register();
            let sent = ctx
                .worker_mgr
                .send_to_exec_target(
                    &binding.target,
                    ServiceToWorker::ReadExecOutput(ReadExecOutputRequest {
                        request_id: read_id.clone(),
                        execution_generation: generation.to_string(),
                        max_bytes: max_bytes
                            .min(desk_agent_protocol::exec_lifecycle::MAX_READ_OUTPUT_BYTES),
                    }),
                )
                .await;
            let tail = match sent {
                Ok(()) => {
                    tokio::time::timeout(crate::daemon::exec_output_reads::READ_TIMEOUT, reply)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten()
                }
                Err(error) => {
                    log::warn!("[router] could not ask the worker for output: {error}");
                    None
                }
            };
            ctx.exec_output_reads.forget(&read_id);
            tail
        }
        None => None,
    };
    let mut reply = match ctx.exec_ledger.describe(generation).await {
        Ok(reply) => reply,
        Err(e) => {
            log::warn!("[router] could not read the exec ledger: {e} (generation={generation})");
            return;
        }
    };
    reply.result_json = None;
    reply.output_tail = output_tail;
    let frame = SignalingModel::new(
        request_id,
        SignalingType::ExecutionStateReported,
        None,
        to,
        serde_json::to_value(&reply).ok(),
        None,
    );
    ctx.reply(&frame);
}

pub(super) async fn handle_resolve_exec_inbound(
    ctx: &RouterContext,
    model: &SignalingModel,
) -> Result<(), RouterError> {
    let request_id = model.request_id.clone();
    let to = model.from_connection_id.clone();

    let data = match model.get_data::<ResolveExecData>() {
        Ok(d) => d,
        Err(e) => {
            log::warn!("[router] bad ResolveExec payload: {e} (request_id={request_id})");
            return Ok(());
        }
    };

    use crate::daemon::exec_approval::TakeOutcome;
    use desk_agent_protocol::exec::ApprovalDecision;

    // Approve / reject are bound to the connection that requested the preview.
    let outcome = ctx
        .exec_approvals
        .take(&data.exec_request_id, to.as_deref());
    match data.decision {
        ApprovalDecision::Reject => {
            match outcome {
                TakeOutcome::Consumed(consumed) => {
                    // Consumed so it cannot be approved later; the control end
                    // already updated its UI, so no result frame is sent. Carry
                    // the source ConfirmExec frame id (stored at park time) so the
                    // rejection is attributed to the real operator on a manager
                    // link, not the reporting host's token owner.
                    ctx.audit
                        .record(
                            AuditEvent::approval_denied(
                                new_audit_event_id(),
                                audit_now(),
                                &data.exec_request_id.0,
                            )
                            .with_task_id(consumed.source_request_id.as_deref()),
                        )
                        .await;
                }
                TakeOutcome::Forbidden => {
                    log::warn!(
                        "[router] ResolveExec(Reject) from a non-owning connection, ignored \
                         (exec_request_id={})",
                        data.exec_request_id.0
                    );
                }
                TakeOutcome::NotFound => {}
            }
            Ok(())
        }
        ApprovalDecision::Approve => {
            let consumed = match outcome {
                TakeOutcome::Consumed(c) => c,
                // Unknown/expired and cross-connection both return the same
                // generic error (do not leak whether the id exists).
                other => {
                    if matches!(other, TakeOutcome::Forbidden) {
                        log::warn!(
                            "[router] ResolveExec(Approve) from a non-owning connection, denied \
                             (exec_request_id={})",
                            data.exec_request_id.0
                        );
                    }
                    send_execution_completed(
                        ctx,
                        &request_id,
                        to,
                        ExecResultPayload {
                            exec_request_id: data.exec_request_id,
                            outcome: AgentOutcome::Err(agent_error(
                                AgentErrorKind::InvalidInput,
                                "approval expired or already used",
                                false,
                                true,
                            )),
                        },
                    );
                    return Ok(());
                }
            };

            // Rebuild against the latest local snapshots before minting an
            // approval token. The device switch is read again, so turning it
            // off after the preview stops the command here.
            let local_policy = ctx.settings.read().await.ai_policy.clone();
            let mode_allows = consumed.classification.decision == ExecDecision::ConfirmRequired
                && consumed.central_allows_commands
                && local_policy.exec_enabled;
            let operator_templates = ctx.command_templates.snapshot();
            let effective_blocklist = ctx.command_blocklist.snapshot();
            let mut refreshed_input = consumed.input.clone();
            desk_diagnose_core::exec_tools::apply_exec_runtime_ceiling(
                &mut refreshed_input,
                local_policy
                    .max_command_runtime_seconds()
                    .saturating_mul(1_000),
            );
            let rebuilt = crate::exec::classify_command_with_policy(
                &refreshed_input,
                &operator_templates,
                &effective_blocklist,
                consumed.admission_policy,
            );
            let draft_matches = rebuilt.draft.as_ref() == Some(&consumed.draft);
            if !mode_allows || rebuilt.classification != consumed.classification || !draft_matches {
                let audit_source = consumed.source_request_id.as_deref();
                ctx.audit
                    .record(
                        AuditEvent::capability_denied(
                            new_audit_event_id(),
                            audit_now(),
                            &data.exec_request_id.0,
                            risk_str(consumed.classification.risk),
                            "execution policy changed after preview".to_string(),
                        )
                        .with_task_id(audit_source),
                    )
                    .await;
                send_execution_completed(
                    ctx,
                    &request_id,
                    to,
                    ExecResultPayload {
                        exec_request_id: data.exec_request_id,
                        outcome: AgentOutcome::Err(agent_error(
                            AgentErrorKind::PermissionDenied,
                            "execution policy changed; preview the command again",
                            false,
                            true,
                        )),
                    },
                );
                return Ok(());
            }

            let capability =
                OperationInput::required_capability(&consumed.classification).map(|c| c.as_str());
            let risk = risk_str(consumed.classification.risk);
            // The ResolveExec frame carrying the approval is what triggers this
            // dispatch, so it is the generation; the ConfirmExec that produced the
            // preview only classified it.
            let (approval_id, plan) = crate::daemon::exec_approval::seal_plan(
                data.exec_request_id.clone(),
                &request_id,
                consumed.draft,
            );
            // Approval granted → capability allowed → command dispatched.
            // ResolveExec is not PDP-wrapped, so the operator ledger key comes
            // from the source ConfirmExec frame request_id stored at park time.
            let xr = data.exec_request_id.0.clone();
            let audit_source = consumed.source_request_id.clone();
            ctx.audit
                .record(
                    AuditEvent::approval_granted(
                        new_audit_event_id(),
                        audit_now(),
                        &xr,
                        &approval_id.0,
                    )
                    .with_task_id(audit_source.as_deref()),
                )
                .await;
            ctx.audit
                .record(
                    AuditEvent::capability_allowed(
                        new_audit_event_id(),
                        audit_now(),
                        &xr,
                        capability,
                        risk,
                    )
                    .with_task_id(audit_source.as_deref()),
                )
                .await;
            ctx.audit
                .record(
                    AuditEvent::command_executed(
                        new_audit_event_id(),
                        audit_now(),
                        &xr,
                        &approval_id.0,
                        capability,
                        risk,
                    )
                    .with_task_id(audit_source.as_deref()),
                )
                .await;
            let result_to = consumed.connection_id.or(to);
            dispatch_exec_plan(
                ctx,
                &request_id,
                result_to,
                plan,
                audit_source,
                data.carrier_id,
            )
            .await;
            Ok(())
        }
    }
}

/// Dispatch a sealed [`ExecPlan`] to the worker for execution. The worker runs
/// the argv verbatim and replies with `WorkerToService::ExecutionCompleted`, which the
/// signaling proxy turns into the outbound `ExecutionCompleted(609)` frame. The
/// `request_id` / `connection_id` are echoed through so the proxy can route that
/// frame back. If the worker is unreachable, synthesize an error result here so
/// the control end still gets a definite answer.
pub(super) async fn dispatch_exec_plan(
    ctx: &RouterContext,
    request_id: &str,
    to_connection_id: Option<String>,
    plan: desk_agent_protocol::exec::ExecPlan,
    audit_source_request_id: Option<String>,
    carrier_id: Option<String>,
) {
    let exec_request_id = plan.exec_request_id.clone();
    let plan_generation = plan.execution_generation.clone();

    let pty_capabilities = current_exec_pty_capabilities(&ctx.settings).await;
    if let Some(reason) = pty_dispatch_refusal(&plan, pty_capabilities) {
        send_execution_completed(
            ctx,
            request_id,
            to_connection_id,
            ExecResultPayload {
                exec_request_id,
                outcome: AgentOutcome::Err(agent_error(
                    AgentErrorKind::UnsupportedCapability,
                    reason,
                    false,
                    true,
                )),
            },
        );
        return;
    }

    // Claim this dispatch in the ledger before the worker can start anything. A
    // redelivered frame is answered from the record instead of run a second time.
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
            send_execution_completed(
                ctx,
                request_id,
                to_connection_id,
                ExecResultPayload {
                    exec_request_id,
                    outcome,
                },
            );
            return;
        }
        ExecAdmission::AcceptedOutcomeUnknown(reason) => {
            // Deliberately not an error that reads as "did not run": the change may
            // already have happened, and saying otherwise would invite a retry of it.
            send_execution_completed(
                ctx,
                request_id,
                to_connection_id,
                ExecResultPayload {
                    exec_request_id,
                    outcome: AgentOutcome::Err(agent_error(
                        AgentErrorKind::Internal,
                        &reason,
                        false,
                        true,
                    )),
                },
            );
            return;
        }
        ExecAdmission::Refused(reason) => {
            send_execution_completed(
                ctx,
                request_id,
                to_connection_id,
                ExecResultPayload {
                    exec_request_id,
                    outcome: AgentOutcome::Err(agent_error(
                        AgentErrorKind::PermissionDenied,
                        &reason,
                        false,
                        true,
                    )),
                },
            );
            return;
        }
        ExecAdmission::AtCapacity(reason) => {
            send_execution_completed(
                ctx,
                request_id,
                to_connection_id,
                ExecResultPayload {
                    exec_request_id,
                    // Retryable: nothing ran, and the ceiling frees up.
                    outcome: AgentOutcome::Err(agent_error(
                        AgentErrorKind::HostAtCapacity,
                        &reason,
                        true,
                        true,
                    )),
                },
            );
            return;
        }
    }

    let target = match ctx
        .worker_mgr
        .exec_worker_target_for_connection(to_connection_id.as_deref())
        .await
    {
        Ok(target) => target,
        Err(reason) => {
            ctx.exec_capacity.release(&plan_generation);
            if let Err(error) = ctx
                .exec_ledger
                .mark_terminal(
                    &plan_generation,
                    crate::daemon::exec_ledger::Terminal::SpawnFailed(reason.clone()),
                )
                .await
            {
                log::error!("[exec-ledger] could not record unavailable original worker: {error}");
            }
            send_execution_completed(
                ctx,
                request_id,
                to_connection_id,
                ExecResultPayload {
                    exec_request_id,
                    outcome: AgentOutcome::Err(agent_error(
                        AgentErrorKind::TargetOffline,
                        &reason,
                        true,
                        true,
                    )),
                },
            );
            return;
        }
    };

    let binding = ctx.exec_capacity.bind(
        &plan_generation,
        crate::daemon::exec_capacity::ExecBinding {
            target: target.clone(),
            owner_connection_id: to_connection_id.clone(),
            daemon_pty: false,
        },
    );
    let dispatch = if let Err(error) = binding {
        Err(error)
    } else if plan.io_mode.is_pty() {
        let carrier_id = carrier_id
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "approved PTY execution has no live carrier".to_string());
        let link = ctx
            .exec_pty_link
            .clone()
            .ok_or_else(|| "this signaling link has no PTY binary carrier".to_string());
        match (carrier_id, link) {
            (Ok(stream_id), Ok(link)) => {
                let payload = desk_ipc_protocol::message::ExecPtyStartPayload {
                    desktop_authority: ctx.file_recovery_authority.clone(),
                    request_id: request_id.to_string(),
                    connection_id: to_connection_id.clone(),
                    exec_pty: pty_capabilities.exec_pty,
                    exec_pty_elevation: pty_capabilities.exec_pty_elevation,
                    stream_id: stream_id.clone(),
                    session_target_id: target.session_target_id.clone(),
                    registration_generation: target.registration_generation,
                    worker_incarnation: target.wire_worker_incarnation,
                    plan,
                    audit_source_request_id,
                    file_recovery: None,
                };
                match link.registry.bind(
                    link.link_id,
                    &payload,
                    target.worker_key.clone(),
                    target.source_incarnation,
                    link.outbound,
                ) {
                    Ok(()) => {
                        let send = ctx
                            .worker_mgr
                            .send_to_exec_target(&target, ServiceToWorker::ExecPtyStart(payload))
                            .await;
                        if send.is_err() {
                            link.registry.remove_stream(
                                &stream_id,
                                desk_agent_protocol::exec_pty::PtyCloseReason::SessionStale,
                            );
                        }
                        send
                    }
                    Err(error) => Err(format!("PTY carrier binding failed: {error}")),
                }
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    } else {
        let payload = ExecPlanPayload {
            desktop_authority: ctx.file_recovery_authority.clone(),
            request_id: request_id.to_string(),
            connection_id: to_connection_id.clone(),
            plan,
            audit_source_request_id,
            file_recovery: None,
            secrets: Default::default(),
        };
        ctx.worker_mgr
            .send_to_exec_target(&target, ServiceToWorker::ExecPlan(payload))
            .await
    };
    if let Err(e) = dispatch {
        // Nothing was started, so the slot is free again immediately.
        ctx.exec_capacity.release(&plan_generation);
        if let Err(error) = ctx
            .exec_ledger
            .mark_terminal(
                &plan_generation,
                crate::daemon::exec_ledger::Terminal::SpawnFailed(e.clone()),
            )
            .await
        {
            log::error!(
                "[exec-ledger] could not record pre-spawn failure {plan_generation}: {error}"
            );
        }
        send_execution_completed(
            ctx,
            request_id,
            to_connection_id,
            ExecResultPayload {
                exec_request_id,
                outcome: AgentOutcome::Err(agent_error(
                    AgentErrorKind::TargetOffline,
                    &format!("worker unavailable: {e}"),
                    true,
                    true,
                )),
            },
        );
    }
}

/// Send a `EdgeExecResult(614)` toward the manager as a notification-style
/// frame, correlated by the per-attempt `request_id`. Used both for the early
/// PEP rejections (synthesized here) and for the worker's completed result
/// (relayed by the signaling proxy).
pub(crate) fn send_edge_execution_completed(
    connection: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    request_id: &str,
    disposition: EdgeExecDisposition,
) {
    let payload = EdgeExecResultPayload {
        request_id: request_id.to_string(),
        disposition,
    };
    if let Some(connection) = connection
        && let Some(text) = crate::daemon::signaling_proxy::typed_signaling_text(
            request_id,
            SignalingType::EdgeExecutionCompleted,
            None,
            &payload,
        )
    {
        let _ = connection.send(text);
    }
}

/// Whether the sealed plan's own render matches the [`ExecPlanDraft`] a validator
/// authoritatively reconstructed, including its I/O mode and snapshot roots.
pub(super) fn plan_matches_draft(
    plan: &ExecPlan,
    expected: &desk_agent_protocol::exec::ExecPlanDraft,
) -> bool {
    plan.matches_draft(expected)
}

/// Source-agnostic PEP checks that every sealed [`ExecPlan`] must pass regardless
/// of how it was rendered: the effective blocklist over the full argv, and the
/// `risk <= max_risk` ceiling. The plan-reproduction check lives in
/// [`validate_agentic_edge_exec`].
pub(super) fn pep_common_checks(
    plan: &ExecPlan,
    max_risk: desk_agent_protocol::RiskLevel,
    blocklist: &[desk_agent_protocol::command_blocklist::BlocklistRule],
) -> Option<String> {
    if let Some(reason) = pep_policy_checks(plan, max_risk, blocklist) {
        return Some(reason);
    }

    // Execution is handed to the worker, so its containment backend must satisfy
    // the sealed tier.
    if plan.containment.required_enforcement
        == desk_agent_protocol::exec::RequiredEnforcement::NativeHard
        && !crate::worker::exec_containment::provides_native_hard()
    {
        return Some("pep_rejected:native_hard_unavailable".to_string());
    }

    None
}

pub(super) fn pep_policy_checks(
    plan: &ExecPlan,
    max_risk: desk_agent_protocol::RiskLevel,
    blocklist: &[desk_agent_protocol::command_blocklist::BlocklistRule],
) -> Option<String> {
    let full_argv: Vec<String> = std::iter::once(plan.program.clone())
        .chain(plan.argv.iter().cloned())
        .collect();
    // A redacted secret cannot be restored; running the placeholder text in its
    // place would act on a wrong value.
    if full_argv
        .iter()
        .any(|arg| crate::redacted_placeholder::contains(arg))
    {
        return Some("pep_rejected:redacted_placeholder".to_string());
    }
    if desk_agent_protocol::exec_policy::privilege_trampoline(&full_argv.join(" ")) {
        return Some("pep_rejected:privilege_trampoline".to_string());
    }
    // The blocklist operates over the full argv (program is `argv[0]`), matched
    // against the effective set (built-in floor on an unsynced link, the manager's
    // built-in-minus-disabled ∪ custom set on a manager link) — never a second
    // compiled-in pass, so an admin-disabled rule is genuinely gone here too.
    let lc = full_argv.join(" ").to_ascii_lowercase();
    if let Some(rule) = desk_agent_protocol::command_blocklist::blocklist_match(blocklist, &lc) {
        return Some(format!("pep_rejected:blocklist:{rule}"));
    }

    // max_risk ceiling (independent of the manager's per-device decision).
    if plan.risk > max_risk {
        return Some(format!(
            "pep_rejected:risk_exceeds_max:{:?}>{:?}",
            plan.risk, max_risk
        ));
    }

    None
}

/// PEP checks for owner secrets on an agentic plan. The central host releases
/// values only for a non-interactive bash, sh or PowerShell script that the
/// owner or the approval AI decided on, over a connection that declared it
/// may carry them; the device checks the same again before any value reaches
/// a worker:
///
/// - the placeholders appear only in the script (the last argument), never in
///   the program, another argument or the working directory;
/// - the script follows the center's quoting rules for its shell;
/// - the referenced set equals the released set, so every placeholder gets
///   its value and no unreferenced value travels further;
/// - the plan is not a PTY or native plan, and its wire authorization is an
///   AI review or a per-action decision;
/// - this connection declared it may carry secrets.
pub(super) fn pep_secret_checks(
    plan: &ExecPlan,
    secrets: &desk_agent_protocol::edge_exec::SecretValues,
    receives_secrets: bool,
) -> Option<String> {
    use desk_diagnose_core::redaction::user_secrets::mentions_secret;
    use desk_diagnose_core::secret_admission::{ScriptShell, admit_script};

    let script = plan.argv.last().map(String::as_str).unwrap_or_default();
    let outside_script = mentions_secret(&plan.program)
        || plan.argv[..plan.argv.len().saturating_sub(1)]
            .iter()
            .any(|arg| mentions_secret(arg))
        || plan.cwd.as_deref().is_some_and(mentions_secret);
    if !outside_script && !mentions_secret(script) && secrets.is_empty() {
        return None;
    }
    if outside_script {
        return Some("pep_rejected:secret_outside_script".to_string());
    }
    if plan.io_mode.is_pty() {
        return Some("pep_rejected:secret_interactive".to_string());
    }
    let shell = match plan.shell {
        desk_agent_protocol::exec::ExecShellKind::Bash
        | desk_agent_protocol::exec::ExecShellKind::Sh => ScriptShell::Posix,
        desk_agent_protocol::exec::ExecShellKind::Powershell => ScriptShell::PowerShell,
        desk_agent_protocol::exec::ExecShellKind::Native => {
            return Some("pep_rejected:secret_native_command".to_string());
        }
    };
    if !matches!(
        plan.authorization,
        desk_agent_protocol::exec::ExecAuthorization::AiReviewed
            | desk_agent_protocol::exec::ExecAuthorization::PerAction
    ) {
        return Some("pep_rejected:secret_authorization".to_string());
    }
    let refs = match admit_script(script, shell) {
        Ok(refs) => refs,
        Err(_) => return Some("pep_rejected:secret_shell_syntax".to_string()),
    };
    if refs.into_iter().collect::<std::collections::BTreeSet<_>>()
        != secrets.0.keys().map(String::as_str).collect()
    {
        return Some("pep_rejected:secret_set_mismatch".to_string());
    }
    if !receives_secrets {
        return Some("pep_rejected:secrets_not_receivable".to_string());
    }
    None
}

/// Re-validate a trusted-central-sealed **agentic** [`ExecPlan`] by re-running the
/// shared command classifier over the daemon-only `validation_input` envelope.
/// Returns the model-safe rejection reason on the first failure, or `None` when
/// the plan passes. Order: common checks (blocklist, risk ceiling) →
/// re-classification.
///
/// The agentic plan was sealed at the trusted central from a per-turn classification of
/// this exact input (built-in **or** operator template, clamped per-turn limits +
/// the input's cwd). The daemon feeds `validation_input` back through the policy-aware classifier with its own operator snapshot and
/// effective blocklist — the same function and tables the central used — and
/// requires the result to be `ConfirmRequired` with a draft that reproduces the
/// sealed plan field-for-field. This naturally covers templates and the explicit
/// owner-interactive free-form basis, along with per-turn clamped limits / cwd.
///
/// Honest boundary: this defeats a tamper that alters only the sealed plan's
/// **executable / classification draft fields** (program, argv, cwd, shell, risk,
/// template_id, limits, fingerprint) — a self-consistent forgery of what would run.
/// It does not by itself vouch for the two id fields that are not on the draft
/// (`exec_request_id`, `approval_id`); those are bound separately in
/// [`handle_edge_exec_request_inbound`] (frame-id match + non-empty approval token),
/// and their values remain transport-trusted central metadata, not an independent
/// cryptographic commitment. The edge trusts the central stamp to mean that the
/// central consumed a one-shot approval; it does not independently prove that UI
/// event. Nor is this a commitment against a central that alters
/// `validation_input` and `plan` in lockstep — manager and the owner's OSS signal
/// are both trusted PDPs in their respective deployments.
pub(super) fn validate_agentic_edge_exec(
    plan: &ExecPlan,
    validation_input: &desk_agent_protocol::ExecInput,
    admission_policy: desk_agent_protocol::authz::ExecAdmissionPolicy,
    max_risk: desk_agent_protocol::RiskLevel,
    templates: &[desk_agent_protocol::command_template::SyncedCommandTemplate],
    blocklist: &[desk_agent_protocol::command_blocklist::BlocklistRule],
) -> Option<String> {
    if plan.execution_basis == desk_agent_protocol::exec::ExecExecutionBasis::OwnerBlocklistOnly
        && admission_policy != desk_agent_protocol::authz::ExecAdmissionPolicy::OwnerInteractive
    {
        return Some("pep_rejected:owner_basis_without_owner_policy".to_string());
    }
    if let Some(reason) = pep_common_checks(plan, max_risk, blocklist) {
        return Some(reason);
    }

    let outcome = desk_diagnose_core::exec_classify::classify_command_with_policy(
        validation_input,
        templates,
        blocklist,
        admission_policy,
    );
    if outcome.classification.decision != ExecDecision::ConfirmRequired {
        return Some("pep_rejected:agentic_not_executable".to_string());
    }
    let Some(expected) = outcome.draft else {
        return Some("pep_rejected:agentic_no_draft".to_string());
    };
    if !plan_matches_draft(plan, &expected) {
        return Some("pep_rejected:agentic_reclassify_drift".to_string());
    }
    // An exempt plan must be exempt for the same reason on this device's own
    // classification.
    if let desk_agent_protocol::exec::ExecAuthorization::ApprovalExemption(exemption) =
        plan.authorization
        && desk_diagnose_core::exec_classify::approval_exemption(&expected) != Some(exemption)
    {
        return Some("pep_rejected:approval_exemption_not_applicable".to_string());
    }

    None
}

#[cfg(test)]
mod df_tests {
    use super::validate_agentic_edge_exec;
    use desk_agent_protocol::authz::ExecAdmissionPolicy;
    use desk_agent_protocol::exec::{
        ApprovalId, ExecPlan, ExecRequestId, ExecSandboxMode, ExecSnapshotRoot,
    };
    use desk_agent_protocol::{ExecInput, ExecTarget, RiskLevel};

    #[test]
    fn df_daemon_validates_zero_write_root_sandbox_plan_and_rejects_tamper() {
        let validation_input = ExecInput {
            target: ExecTarget::Shell {
                shell: "bash".into(),
            },
            command: "echo hi".into(),
            cwd: None,
            timeout_ms: 5_000,
            max_stdout_bytes: 65_536,
            max_stderr_bytes: 65_536,
            io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
            run_mode: Default::default(),
            snapshot_roots: Vec::new(),
            sandbox_mode: ExecSandboxMode::Sandboxed,
        };
        let outcome = desk_diagnose_core::exec_classify::classify_command_with_policy(
            &validation_input,
            &[],
            &[],
            ExecAdmissionPolicy::OwnerInteractive,
        );
        let draft = outcome.draft.expect("valid sandboxed draft");
        let plan = ExecPlan::from_draft(
            ExecRequestId("exec-1".into()),
            "gen-1",
            ApprovalId("appr-1".into()),
            draft,
        );
        assert_eq!(
            validate_agentic_edge_exec(
                &plan,
                &validation_input,
                ExecAdmissionPolicy::OwnerInteractive,
                RiskLevel::Critical,
                &[],
                &[],
            ),
            None
        );

        // Tampering sandbox_mode on the plan fails daemon reclassification check.
        let mut tampered_mode = plan.clone();
        tampered_mode.sandbox_mode = ExecSandboxMode::Unrestricted;
        assert_eq!(
            validate_agentic_edge_exec(
                &tampered_mode,
                &validation_input,
                ExecAdmissionPolicy::OwnerInteractive,
                RiskLevel::Critical,
                &[],
                &[],
            ),
            Some("pep_rejected:agentic_reclassify_drift".into())
        );

        // Tampering frozen snapshot_roots on the plan fails daemon reclassification check.
        let mut tampered_roots = plan;
        tampered_roots.snapshot_roots.push(ExecSnapshotRoot::Cwd {
            path: "/Users/alice".into(),
        });
        assert_eq!(
            validate_agentic_edge_exec(
                &tampered_roots,
                &validation_input,
                ExecAdmissionPolicy::OwnerInteractive,
                RiskLevel::Critical,
                &[],
                &[],
            ),
            Some("pep_rejected:agentic_reclassify_drift".into())
        );
    }
}
