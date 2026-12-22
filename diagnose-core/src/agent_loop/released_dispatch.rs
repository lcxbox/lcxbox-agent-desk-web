//! Continue the model step an approval resume released, before the model is
//! called again.
//!
//! The model issued these exact calls once. The released call runs first, if
//! its approval covers it; the step's later calls then run in order through
//! the normal per-call processing. A call requested up front runs under its
//! own decision. Every host authorization and dispatch check still applies,
//! and a call an approval no longer covers is closed, never proposed again.
use super::phases::LoopState;
use super::*;

/// Closed result when the approval no longer covers the released call.
const NOT_COVERED: &str = "not executed: this operation or target is no longer valid. Check current resources and task scope before continuing.";
/// Closed result of a call whose request ended without a decision.
const EXPIRED_OR_WITHDRAWN: &str =
    "not executed: this operation expired or was withdrawn. Do not automatically resubmit it.";
/// Closed result of the step's calls once its issuing data has expired.
const ENVELOPE_EXPIRED: &str =
    "not executed: the data for this step expired. Obtain fresh observations before continuing.";

/// Turn-local inputs of the resume iteration that the continued step needs.
pub(super) struct Continuation<'s, 'a> {
    pub exposed: &'s Vec<&'a RegisteredTool>,
    pub raw_provider_exposed: &'s Vec<RegisteredTool>,
    pub disclosure_enabled: bool,
    pub authority: &'s Option<crate::grant_disclosure::GrantDisclosureSnapshot>,
    pub request_devices: &'s Vec<crate::request_devices::RequestDevice>,
    pub selected_reads: &'s Vec<(RegisteredTool, bool)>,
    pub step_inventory: &'s Option<Vec<crate::capability_availability::CapabilityAvailability>>,
    pub permission_candidates: &'s [RegisteredTool],
    pub deferred_builtin_tools: &'s [RegisteredTool],
    pub pinned_context: &'s crate::model_context::PinnedContextPolicy,
    pub skill_catalog: &'s crate::skills::SkillCatalog,
    pub planning_goal: &'s Option<Box<crate::goal::GoalRun>>,
}

/// The calls of the agent message at `issuing`, in call order.
fn issued_calls(
    session: &crate::session::PersistedAgentSession,
    issuing: usize,
) -> Vec<crate::chat::ToolCall> {
    session.conversation[issuing]
        .tool_calls
        .iter()
        .map(|call| crate::chat::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        })
        .collect()
}

/// Record `id` as the marker call being dispatched, or clear it.
pub(super) fn set_dispatching(
    session: &mut crate::session::PersistedAgentSession,
    id: Option<&str>,
) {
    if let Some(released) = session.released_permission_call.as_mut() {
        released.dispatching = id.map(str::to_owned);
    }
}

/// Run the released call, then the rest of its step, and clear the release.
pub(super) async fn run<M: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut crate::session::PersistedAgentSession,
    turn_id: &str,
    continuation: Continuation<'_, '_>,
    state: &mut LoopState<M>,
    sink: &mut dyn TurnSink,
) -> Result<Option<LoopOutcome>, AgentError> {
    let Some(released) = session.released_permission_call.clone() else {
        return Ok(None);
    };
    let Some(issuing) = session.marker_issuing_index(&released) else {
        session.released_permission_call = None;
        deps.session_seam.save(session).await?;
        return Ok(None);
    };
    let calls = issued_calls(session, issuing);
    let parent = session.conversation[issuing].data_envelope.clone();
    let issuing_message_id = session.conversation[issuing].message_id.clone();
    // Results bind to the issuing message's data: once it has expired, none of
    // the step's calls can run.
    if parent.as_ref().is_some_and(|envelope| {
        current_unix_ms(deps.clock)
            .is_ok_and(|now| crate::model_egress::envelope_expires_by(envelope, now))
    }) {
        let closed_ids = session.close_released_unstarted(ENVELOPE_EXPIRED, ENVELOPE_EXPIRED)?;
        state.pending_wait_ends.extend(
            crate::model_observability::permission::PendingWaitEnds::collect_for_closed_ids(
                session,
                &closed_ids,
            ),
        );
        for id in closed_ids {
            finish_tool(session, &id, false, sink);
        }
        session.released_permission_call = None;
        deps.session_seam.save(session).await?;
        flush_pending_wait_ends(deps, session, &mut state.pending_wait_ends);
        return Ok(None);
    }
    let pending = calls
        .iter()
        .filter(|call| released.pending_call_ids.contains(&call.id))
        .cloned()
        .collect::<Vec<_>>();
    let Continuation {
        exposed,
        raw_provider_exposed,
        disclosure_enabled,
        authority,
        request_devices,
        selected_reads,
        step_inventory,
        permission_candidates,
        deferred_builtin_tools,
        pinned_context,
        skill_catalog,
        planning_goal,
    } = continuation;
    let mut prior_ui_writes = released.prior_ui_writes.clone();
    let context = permission_proposal::ProposalContext {
        authority: authority.as_ref(),
        request_devices,
        selected_reads,
        step_inventory: step_inventory.as_deref(),
        permission_candidates,
        remaining: &pending,
        parent_envelope: parent.as_ref(),
        issuing_message_id: &issuing_message_id,
        planning: None,
        command_policy: None,
        prior_ui_writes: &[],
    };
    let mut halted = None;
    if let Some(call) = calls.iter().find(|call| call.id == released.tool_call_id)
        && !session.answered_after(issuing, &call.id)
    {
        // Saved before the call can run, so settlement and recovery never
        // close a call that may have run as one that did not.
        session.advance_steering_phase();
        set_dispatching(session, Some(&call.id));
        deps.session_seam.save(session).await?;
        flush_pending_wait_ends(deps, session, &mut state.pending_wait_ends);
        match dispatch(
            deps,
            session,
            turn_id,
            exposed,
            &released.request_id,
            call,
            &calls,
            context,
            &mut prior_ui_writes,
            &mut state.mint,
            &mut state.exact_mismatch_hinted,
            &mut state.pending_wait_ends,
            sink,
        )
        .await
        {
            Ok(DispatchResult {
                loop_outcome,
                halted: halt,
                executed,
            }) => {
                set_dispatching(session, None);
                if executed && is_ui_write_tool(&call.name) {
                    sync_released_prior_ui_writes(session, &prior_ui_writes);
                }
                if loop_outcome.is_some() {
                    deps.session_seam.save(session).await?;
                    flush_pending_wait_ends(deps, session, &mut state.pending_wait_ends);
                    return Ok(loop_outcome);
                }
                halted = halt;
            }
            Err(error) => {
                if !session.answered_after(issuing, &call.id) {
                    record_failure(
                        session,
                        exposed,
                        call,
                        context,
                        &mut state.mint,
                        sink,
                        &error,
                    )?;
                }
                set_dispatching(session, None);
                return Err(error);
            }
        }
    }
    let start = calls
        .iter()
        .position(|call| pending.iter().any(|pending| pending.id == call.id))
        .unwrap_or(calls.len());
    let owned_exposed = exposed
        .iter()
        .map(|tool| (*tool).clone())
        .collect::<Vec<_>>();
    let model_tool_definitions = exposed
        .iter()
        .map(|tool| {
            let mut spec = tool.spec.clone();
            crate::ui_model_ids::project_tool(&mut spec);
            (spec.name.clone(), spec)
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let request_message_ids = HashSet::new();
    let tool_batch = crate::model_observability::tool::ToolBatch::default();
    let mut attachment_read_budget = 0;
    let outcome = crate::future::checked_boxed(|| {
        step_calls::run(
            deps,
            session,
            turn_id,
            step_calls::StepCalls {
                history_key: None,
                calls: &calls,
                parent_envelope: parent.as_ref(),
                response_message_id: &issuing_message_id,
                request_message_ids: &request_message_ids,
                exposed,
                owned_exposed: &owned_exposed,
                raw_provider_exposed,
                model_tool_definitions: &model_tool_definitions,
                disclosure_enabled,
                authority,
                request_devices,
                selected_reads,
                step_inventory,
                permission_candidates,
                deferred_builtin_tools,
                pinned_context,
                skill_catalog,
                planning_goal,
                tool_batch: &tool_batch,
                continuation: true,
                prior_ui_writes: &mut prior_ui_writes,
                finalization: None,
            },
            start,
            halted,
            &mut attachment_read_budget,
            state,
            sink,
        )
    })
    .await?;
    if outcome.is_some() {
        return Ok(outcome);
    }
    session.released_permission_call = None;
    session.advance_steering_phase();
    deps.session_seam.save(session).await?;
    flush_pending_wait_ends(deps, session, &mut state.pending_wait_ends);
    Ok(None)
}

/// The only result of a released call whose run ended in an error. A write may
/// already have taken effect, so it is reported as an unknown outcome to check
/// before retrying, never as a failure inviting a repeat; a read reports its
/// error. A call no longer exposed was closed (or failed to be) by `dispatch`.
fn record_failure<F: FnMut() -> String>(
    session: &mut crate::session::PersistedAgentSession,
    exposed: &[&RegisteredTool],
    call: &crate::chat::ToolCall,
    context: permission_proposal::ProposalContext<'_>,
    mint: &mut F,
    sink: &mut dyn TurnSink,
    error: &AgentError,
) -> Result<(), AgentError> {
    let Some(tool) = exposed.iter().find(|tool| tool.name() == call.name) else {
        return Ok(());
    };
    // A background command may already hold its durable task id: the failed
    // turn's recovery answers its call from that record, keeping the task
    // running, or closes it as not executed when nothing was dispatched.
    if call.name == crate::exec_tools::EXEC_TOOL_NAME
        && crate::exec_tools::call_run_mode(call).is_background()
        && recovers_failed_turn(session)
    {
        return Ok(());
    }
    if matches!(tool.effect, ToolEffect::Mutating) {
        session.ui_references.unknown_file_outcome(&call.id);
        append_internal_tool_result(
            session,
            context.parent_envelope,
            mint(),
            &call.id,
            &crate::model_content::ModelContent::constant(crate::session::RECOVER_OUTCOME_UNKNOWN),
            ServerResultSource::ExecutionOutcomeUnknown,
        )?;
    } else {
        append_tool_error(
            session,
            context.parent_envelope,
            mint(),
            call,
            &crate::model_content::ToolError::host(error),
        )?;
    }
    finish_tool(session, &call.id, false, sink);
    Ok(())
}

/// Closed result when the turn failed before the released call ran.
const NOT_STARTED: &str =
    "not executed: the turn ended before this approved call ran; call it again if still needed";

/// Settle a released step whose turn ended before its calls ran: the
/// released call and each pending call get their only result, except the
/// call being dispatched, which its origin's recovery reconciles. The marker
/// stays until the turn finishes.
pub(super) fn close_unstarted(
    session: &mut crate::session::PersistedAgentSession,
    sink: &mut dyn TurnSink,
) -> Result<Vec<String>, AgentError> {
    let closed_ids =
        session.close_released_unstarted(NOT_STARTED, crate::session::RELEASED_TURN_ENDED)?;
    for id in &closed_ids {
        finish_tool(session, id, false, sink);
    }
    Ok(closed_ids)
}

#[derive(Debug, Clone)]
pub(super) struct DispatchResult {
    pub loop_outcome: Option<LoopOutcome>,
    pub halted: Option<crate::model_content::ModelContent>,
    pub executed: bool,
}

fn sync_released_prior_ui_writes(
    session: &mut crate::session::PersistedAgentSession,
    prior_ui_writes: &[crate::session::PriorUiWriteState],
) {
    if let Some(released) = session.released_permission_call.as_mut() {
        released.prior_ui_writes = prior_ui_writes.to_vec();
    }
}

/// Dispatch a call of a released step under the decision of `request_id`.
/// Returns the outcome ending the turn, the halt note for commands, and whether
/// a mutating call confirmed execution.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch<F: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut crate::session::PersistedAgentSession,
    turn_id: &str,
    exposed: &[&RegisteredTool],
    request_id: &str,
    call: &crate::chat::ToolCall,
    all_calls: &[crate::chat::ToolCall],
    context: permission_proposal::ProposalContext<'_>,
    prior_ui_writes: &mut Vec<crate::session::PriorUiWriteState>,
    mint: &mut F,
    hinted: &mut HashSet<String>,
    pending_wait_ends: &mut crate::model_observability::permission::PendingWaitEnds,
    sink: &mut dyn TurnSink,
) -> Result<DispatchResult, AgentError> {
    let ui_write = is_ui_write_tool(&call.name);
    if ui_write {
        // Keep any pre-pause Resolved device intact while recording the pause bit
        // even across refusal, admission, or re-resolution early exits.
        crate::session::upsert_prior_ui_write(
            prior_ui_writes,
            &call.id,
            crate::session::PriorUiWriteTarget::Unknown,
            false,
            true,
            false,
        );
        sync_released_prior_ui_writes(session, prior_ui_writes);
    }
    let stopped = DispatchResult {
        loop_outcome: None,
        halted: None,
        executed: false,
    };
    if let Some((refusal, status)) = refusal(session, request_id, &call.id) {
        close_content(
            session,
            call,
            context,
            mint,
            pending_wait_ends,
            sink,
            &refusal,
            status,
        )?;
        return Ok(stopped);
    }
    // The secrets of this turn's snapshot decide; one deleted while the
    // approval was pending is no longer usable.
    if let Err(error) = crate::secret_admission::admit_call(call, &deps.known_secrets) {
        close(
            session,
            call,
            context,
            mint,
            pending_wait_ends,
            sink,
            error.message(),
        )?;
        return Ok(stopped);
    }
    let Some(tool) = exposed
        .iter()
        .find(|tool| tool.name() == call.name)
        .copied()
    else {
        close(
            session,
            call,
            context,
            mint,
            pending_wait_ends,
            sink,
            NOT_COVERED,
        )?;
        return Ok(stopped);
    };
    if defer_write(tool.effect, prior_ui_writes) {
        close(
            session,
            call,
            context,
            mint,
            pending_wait_ends,
            sink,
            WRITE_DEFERRED,
        )?;
        return Ok(stopped);
    }
    let pre_requested = session
        .released_permission_call
        .as_ref()
        .is_some_and(|released| released.pre_requested_for(&call.id).is_some());
    let recovered = session
        .capability_disclosure
        .recovered_call_ids
        .contains(&call.id);
    if pre_requested || recovered {
        let mut spec = tool.spec.clone();
        crate::ui_model_ids::project_tool(&mut spec);
        if lookup_for_session(std::slice::from_ref(tool), &call.name, session).is_none()
            || step_calls::validate_model_call(call, &spec).is_err()
        {
            close(
                session,
                call,
                context,
                mint,
                pending_wait_ends,
                sink,
                NOT_COVERED,
            )?;
            return Ok(stopped);
        }
        if pre_requested
            && session.surface == crate::session::AgentSessionSurface::AiAgent
            && deps.capability_inventory.is_some()
            && let Some(registry) = deps.provider_registry
        {
            session.capability_disclosure.record_model_use(
                tool.name(),
                registry.capability_for_tool(tool.name()).is_some(),
            );
        }
    }
    let resolved = crate::resolved_call::ResolvedCall::resolve(
        call,
        session,
        context.issuing_message_id,
        if crate::ui_model_ids::needs_resolution(&call.name) {
            current_unix_ms(deps.clock)?
        } else {
            0
        },
        (call.name == crate::provider_preflight::text_file::RESTORE_CHANGES_TOOL)
            .then_some(request_id),
    );
    let resolved = match resolved {
        Ok(resolved)
            if session
                .released_permission_call
                .as_ref()
                .is_some_and(|marker| marker.covers(session, request_id, &resolved)) =>
        {
            resolved
        }
        _ => {
            close(
                session,
                call,
                context,
                mint,
                pending_wait_ends,
                sink,
                NOT_COVERED,
            )?;
            return Ok(stopped);
        }
    };
    if ui_write {
        crate::session::upsert_prior_ui_write(
            prior_ui_writes,
            &call.id,
            resolve_ui_write_target(session, &resolved),
            false,
            true,
            false,
        );
        sync_released_prior_ui_writes(session, prior_ui_writes);
    }
    crate::file_handles::remember_call(session, call, &resolved);
    let observation = crate::model_observability::tool::ToolObservation::default();
    match tool.effect {
        ToolEffect::ReadOnly | ToolEffect::ExternalRead | ToolEffect::ActionPreview => {
            if let Some(call_index) = all_calls
                .iter()
                .position(|candidate| candidate.id == call.id)
                && should_skip_dependent_ui_wait(
                    session,
                    all_calls,
                    call_index,
                    &resolved,
                    prior_ui_writes,
                    context.parent_envelope,
                    mint,
                    Some(pending_wait_ends),
                    sink,
                )?
            {
                return Ok(stopped);
            }
            let read_context = permission_proposal::ProposalContext {
                prior_ui_writes: prior_ui_writes.as_slice(),
                ..context
            };
            let loop_outcome = crate::future::checked_boxed(|| {
                read_call::run(
                    deps,
                    session,
                    &resolved,
                    read_call::ReadCall {
                        turn_id,
                        tool,
                        selected_device_read: crate::request_devices::is_selected_read_tool(
                            tool, session,
                        ),
                        selected_browser: crate::request_devices::is_selected_action_tool(
                            tool, session,
                        ),
                        replay: true,
                    },
                    read_context,
                    mint,
                    hinted,
                    &observation,
                    pending_wait_ends,
                    sink,
                )
            })
            .await?;
            Ok(DispatchResult {
                loop_outcome,
                halted: None,
                executed: false,
            })
        }
        ToolEffect::Mutating => {
            let mut halted = None;
            let mut grant_required = None;
            let MutatingRunResult {
                loop_outcome,
                executed,
                needs_replan,
            } = crate::future::checked_boxed(|| {
                run_mutating(
                    deps,
                    session,
                    turn_id,
                    &resolved,
                    context.remaining,
                    mint,
                    &mut halted,
                    &mut grant_required,
                    sink,
                    &observation,
                    prior_ui_writes.as_slice(),
                )
            })
            .await?;
            if ui_write {
                crate::session::upsert_prior_ui_write(
                    prior_ui_writes,
                    &call.id,
                    resolve_ui_write_target(session, &resolved),
                    executed,
                    true,
                    needs_replan,
                );
                sync_released_prior_ui_writes(session, prior_ui_writes);
            }
            if grant_required.is_some() {
                close(
                    session,
                    call,
                    context,
                    mint,
                    pending_wait_ends,
                    sink,
                    NOT_COVERED,
                )?;
            }
            Ok(DispatchResult {
                loop_outcome,
                halted,
                executed,
            })
        }
        _ => {
            close(
                session,
                call,
                context,
                mint,
                pending_wait_ends,
                sink,
                NOT_COVERED,
            )?;
            Ok(stopped)
        }
    }
}

/// Only the exact approved versions and roots may cross a restore's pause.
pub(crate) fn released_restore(
    session: &crate::session::PersistedAgentSession,
    request_id: &str,
    call: &crate::chat::ToolCall,
) -> Result<crate::chat::ToolCall, AgentError> {
    let invalid = || crate::subagent::invalid(NOT_COVERED);
    let request = session
        .permission_requests
        .iter()
        .find(|r| r.request_id == request_id)
        .ok_or_else(invalid)?;
    let item = request
        .items
        .iter()
        .find(|item| item.item_id == released_item_id(session, request_id, &call.id))
        .filter(|item| item.tool_name == call.name)
        .ok_or_else(invalid)?;
    let mut approved: serde_json::Value =
        serde_json::from_str(item.canonical_input_json.as_deref().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
    let mut selection = approved.clone();
    crate::provider_preflight::text_file::project_restore_input(&mut selection);
    let mut model: serde_json::Value =
        serde_json::from_str(&call.arguments_json).map_err(|_| invalid())?;
    let target_ref = model
        .as_object_mut()
        .ok_or_else(invalid)?
        .remove("target_ref");
    if model != selection {
        return Err(invalid());
    }
    if let Some(target) = &item.selected_device_target {
        if !session
            .agent_request_device(&target.target_ref)
            .is_some_and(|t| t.device_id == target.device_id)
            || target_ref
                .as_ref()
                .is_some_and(|v| v.as_str() != Some(&target.target_ref))
        {
            return Err(invalid());
        }
        approved["target_ref"] = serde_json::Value::String(target.target_ref.clone());
    } else if target_ref.is_some() {
        return Err(invalid());
    }
    Ok(crate::chat::ToolCall {
        arguments_json: approved.to_string(),
        ..call.clone()
    })
}

fn released_item_id<'a>(
    session: &'a crate::session::PersistedAgentSession,
    request: &str,
    call: &'a str,
) -> &'a str {
    session
        .released_permission_call
        .as_ref()
        .map_or(call, |marker| marker.item_id(request, call))
}

/// The recorded refusal of call `call_id`'s item in request `request_id`, if
/// any. A refusal skips only this call; the step's other calls still run.
fn refusal(
    session: &crate::session::PersistedAgentSession,
    request_id: &str,
    call_id: &str,
) -> Option<(crate::model_content::ModelContent, ToolStatus)> {
    let item_id = released_item_id(session, request_id, call_id);
    let item = session
        .permission_decisions
        .iter()
        .find(|decision| decision.request_id == request_id)
        .and_then(|decision| decision.items.iter().find(|item| item.item_id == item_id));
    let state = session
        .permission_requests
        .iter()
        .find(|r| r.request_id == request_id)
        .map(|r| r.state);
    refusal_for_item(session, request_id, call_id, item, state)
}

pub(super) fn refusal_for_item(
    session: &crate::session::PersistedAgentSession,
    request_id: &str,
    call_id: &str,
    item: Option<&crate::dynamic_run::PermissionItemDisposition>,
    state: Option<crate::dynamic_run::PermissionRequestState>,
) -> Option<(crate::model_content::ModelContent, ToolStatus)> {
    use crate::dynamic_run::{PermissionDecisionActor as Actor, PermissionRequestState as State};
    use crate::model_content::ModelContent;
    Some(match item {
        Some(item) if item.approved => return None,
        Some(item) if item.actor == Actor::System && item.review_limited => (
            ModelContent::constant(crate::approval_review::denial::LIMIT_REASON),
            ToolStatus::NotExecuted,
        ),
        Some(item) if item.actor == Actor::Owner => (
            ModelContent::constant("not executed: the owner refused this call"),
            ToolStatus::Denied,
        ),
        Some(item) if item.actor == Actor::AiApproval => (
            if item.item_id == call_id
                && let Some(proof) = &item.denial
            {
                let parent = crate::proposal_review::provenance::requesting_output(
                    session, request_id, call_id,
                );
                crate::proposal_review::provenance::denial_base(
                    session,
                    parent,
                    item.reason_code,
                    proof,
                )
            } else {
                crate::approval_review::action_denial_content(item.reason_code)
            },
            ToolStatus::Denied,
        ),
        None if state.is_some_and(|s| {
            matches!(
                s,
                State::Withdrawn | State::NeedsRevalidation | State::Replaced
            )
        }) =>
        {
            (
                ModelContent::constant(EXPIRED_OR_WITHDRAWN),
                if state == Some(State::Replaced) {
                    ToolStatus::Superseded
                } else {
                    ToolStatus::NotExecuted
                },
            )
        }
        _ => (
            ModelContent::constant("not executed: this call was not approved"),
            ToolStatus::NotExecuted,
        ),
    })
}

/// A released call that cannot run under its approval is closed, not proposed.
pub(super) fn close_unauthorized<F: FnMut() -> String>(
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    context: permission_proposal::ProposalContext<'_>,
    mint: &mut F,
    pending_wait_ends: &mut crate::model_observability::permission::PendingWaitEnds,
    sink: &mut dyn TurnSink,
) -> Result<(), AgentError> {
    close(
        session,
        call,
        context,
        mint,
        pending_wait_ends,
        sink,
        NOT_COVERED,
    )
}

#[allow(clippy::too_many_arguments)]
fn close<F: FnMut() -> String>(
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    context: permission_proposal::ProposalContext<'_>,
    mint: &mut F,
    pending_wait_ends: &mut crate::model_observability::permission::PendingWaitEnds,
    sink: &mut dyn TurnSink,
    text: &'static str,
) -> Result<(), AgentError> {
    close_content(
        session,
        call,
        context,
        mint,
        pending_wait_ends,
        sink,
        &crate::model_content::ModelContent::constant(text),
        ToolStatus::NotExecuted,
    )
}

#[allow(clippy::too_many_arguments)]
fn close_content<F: FnMut() -> String>(
    session: &mut crate::session::PersistedAgentSession,
    call: &crate::chat::ToolCall,
    context: permission_proposal::ProposalContext<'_>,
    mint: &mut F,
    pending_wait_ends: &mut crate::model_observability::permission::PendingWaitEnds,
    sink: &mut dyn TurnSink,
    content: &crate::model_content::ModelContent,
    status: ToolStatus,
) -> Result<(), AgentError> {
    if let Some((alias, wait)) = crate::model_observability::permission::classify_ui_wait_call(
        session,
        &call.id,
        context.prior_ui_writes,
        true,
        crate::model_observability::UiWaitOutcomeKind::NotExecutedOther,
    ) {
        pending_wait_ends.push(call.id.clone(), alias, wait);
    }
    append_internal_tool_result(
        session,
        context.parent_envelope,
        mint(),
        &call.id,
        content,
        ServerResultSource::PermissionResumeNotExecuted,
    )?;
    finish_tool_as(session, &call.id, false, sink, status);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ToolCallRef};
    use crate::seam::NullTurnSink;

    fn session_with_call(name: &str) -> crate::session::PersistedAgentSession {
        let mut session = crate::session::PersistedAgentSession::new(
            "run",
            "actor",
            "device",
            1,
            desk_agent_protocol::AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-11-17T00:00:00Z",
        );
        session.conversation.push(ChatMessage::agent_tool_calls(
            "assistant",
            "",
            vec![ToolCallRef {
                id: "call".into(),
                name: name.into(),
                arguments_json: "{}".into(),
            }],
        ));
        session
    }

    fn results(session: &crate::session::PersistedAgentSession) -> Vec<&str> {
        session
            .conversation
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some("call"))
            .map(|message| message.text.as_str())
            .collect()
    }

    fn tool(name: &str, effect: ToolEffect) -> RegisteredTool {
        RegisteredTool {
            spec: crate::chat::ToolSpec {
                name: name.into(),
                description: String::new(),
                parameters_schema: serde_json::json!({}),
            },
            required_device_capability: None,
            effect,
        }
    }

    fn context() -> permission_proposal::ProposalContext<'static> {
        permission_proposal::ProposalContext {
            authority: None,
            request_devices: &[],
            selected_reads: &[],
            step_inventory: None,
            permission_candidates: &[],
            remaining: &[],
            parent_envelope: None,
            issuing_message_id: "",
            planning: None,
            command_policy: None,
            prior_ui_writes: &[],
        }
    }

    fn error() -> AgentError {
        AgentError {
            kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
            message: "the read result could not be recorded".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        }
    }

    #[test]
    fn a_release_that_never_ran_is_closed_once_and_frees_the_slot() {
        let mut session = session_with_call("read_text_file");
        session.input_revision = 1;
        session.pause_for_permission(crate::session::AwaitingPermission {
            tool_call_id: "call".into(),
            request_id: "request".into(),
            ..Default::default()
        });
        session.released_permission_call = session.awaiting_permission.take();
        close_unstarted(&mut session, &mut NullTurnSink).unwrap();
        // The marker stays for recovery until the turn finishes.
        assert!(session.released_permission_call.is_some());
        assert_eq!(results(&session), [NOT_STARTED]);
        assert!(session.unclosed_tool_call_ids().is_empty());
        // A call that already has its result is not answered again.
        close_unstarted(&mut session, &mut NullTurnSink).unwrap();
        assert_eq!(results(&session).len(), 1);
    }

    #[test]
    fn a_failed_released_read_reports_its_error_and_a_write_an_unknown_outcome() {
        let call = crate::chat::ToolCall {
            id: "call".into(),
            name: "read_text_file".into(),
            arguments_json: "{}".into(),
        };
        let mut ids = 0;
        let mut mint = || {
            ids += 1;
            format!("m{ids}")
        };

        let mut read = session_with_call("read_text_file");
        let exposed = tool("read_text_file", ToolEffect::ReadOnly);
        record_failure(
            &mut read,
            &[&exposed],
            &call,
            context(),
            &mut mint,
            &mut NullTurnSink,
            &error(),
        )
        .unwrap();
        let [text] = results(&read)[..] else {
            panic!("one result")
        };
        assert!(
            text.contains("the read result could not be recorded"),
            "{text}"
        );

        // A write may have taken effect: never report it as a plain failure.
        let mut write = session_with_call("read_text_file");
        let exposed = tool("read_text_file", ToolEffect::Mutating);
        record_failure(
            &mut write,
            &[&exposed],
            &call,
            context(),
            &mut mint,
            &mut NullTurnSink,
            &error(),
        )
        .unwrap();
        assert_eq!(results(&write), [crate::session::RECOVER_OUTCOME_UNKNOWN]);

        // A call no longer exposed was handled by dispatch itself.
        let mut gone = session_with_call("read_text_file");
        record_failure(
            &mut gone,
            &[],
            &call,
            context(),
            &mut mint,
            &mut NullTurnSink,
            &error(),
        )
        .unwrap();
        assert!(results(&gone).is_empty());
    }

    /// A failed released background command is left to the failed turn's
    /// recovery, which answers it from its durable task; a foreground one, and
    /// a goal turn without that recovery, still report an unknown outcome.
    #[test]
    fn a_failed_released_background_command_is_left_to_turn_recovery() {
        let command = |background: bool| crate::chat::ToolCall {
            id: "call".into(),
            name: crate::exec_tools::EXEC_TOOL_NAME.into(),
            arguments_json: serde_json::json!({
                "shell": "bash",
                "command": "npm run dev",
                "run_in_background": background,
            })
            .to_string(),
        };
        let exposed = tool(crate::exec_tools::EXEC_TOOL_NAME, ToolEffect::Mutating);
        let mut ids = 0;
        let mut mint = || {
            ids += 1;
            format!("m{ids}")
        };
        let mut fail = |session: &mut crate::session::PersistedAgentSession, background| {
            record_failure(
                session,
                &[&exposed],
                &command(background),
                context(),
                &mut mint,
                &mut NullTurnSink,
                &error(),
            )
            .unwrap();
        };

        let mut service = session_with_call(crate::exec_tools::EXEC_TOOL_NAME);
        fail(&mut service, true);
        assert!(results(&service).is_empty());
        assert_eq!(service.unclosed_tool_call_ids(), ["call"]);

        let mut short = session_with_call(crate::exec_tools::EXEC_TOOL_NAME);
        fail(&mut short, false);
        assert_eq!(results(&short), [crate::session::RECOVER_OUTCOME_UNKNOWN]);

        let mut goal = session_with_call(crate::exec_tools::EXEC_TOOL_NAME);
        goal.trigger_origin = crate::session::TriggerOrigin::GoalContinuation;
        fail(&mut goal, true);
        assert_eq!(results(&goal), [crate::session::RECOVER_OUTCOME_UNKNOWN]);
    }

    #[test]
    fn d_b_released_dispatch_ai_refusal_persists_only_closed_code_and_guidance() {
        use crate::approval_review::ApprovalReasonCode;
        use crate::dynamic_run::{
            AGENT_RUN_EVENT_SCHEMA_VERSION, AgentRunEvent, AgentRunEventKind,
            AiPermissionDecisionEvidence, PermissionDecidedEvent, PermissionDecisionItem,
            PermissionDecisionProjection, PermissionDecisionSource, PermissionItemDecision,
            PermissionRequestState,
        };
        let raw_secret_reviewer_text = "SENSITIVE_REVIEWER_RAW_TEXT_DO_NOT_PERSIST";
        let decided_event = PermissionDecidedEvent {
            event: AgentRunEvent {
                schema_version: AGENT_RUN_EVENT_SCHEMA_VERSION,
                event_id: "evt-1".into(),
                run_id: "run".into(),
                event_seq: 1,
                input_revision: 1,
                kind: AgentRunEventKind::PermissionDecided,
                correlation_id: Some("req-1".into()),
                source_envelope_ids: Vec::new(),
                result_envelope_ids: Vec::new(),
                created_at: "2026-11-17T00:00:00Z".into(),
            },
            request_id: "req-1".into(),
            request_input_revision: 1,
            resulting_state: PermissionRequestState::Denied,
            items: vec![PermissionDecisionItem {
                item_id: "call".into(),
                decision: PermissionItemDecision::Deny,
            }],
            decision_source: PermissionDecisionSource::AutomaticReview {
                delegation_id: "del-1".into(),
                delegation_revision: 1,
                reviews: vec![AiPermissionDecisionEvidence {
                    item_id: "call".into(),
                    candidate_id: "cand-1".into(),
                    candidate_expires_at_unix_ms: 9_999_999_999_000,
                    model_config_revision: 1,
                    reason_code: "exceeds_task".into(),
                    reason: raw_secret_reviewer_text.into(),
                    provenance: Some(crate::proposal_review::provenance::ReviewProvenance {
                        verifiable: true,
                        evidence: vec![],
                        stored: vec![],
                        feedback: Some(Box::new(crate::proposal_review::provenance::Feedback {
                            text: "Verify which window is active".into(),
                            linked: Default::default(),
                        })),
                    }),
                }],
                failures: Vec::new(),
                goal_binding: None,
            },
        };
        let projection = PermissionDecisionProjection::from_event(&decided_event).unwrap();
        assert_eq!(
            projection.items[0].reason_code,
            Some(ApprovalReasonCode::ExceedsTask)
        );

        let mut session = session_with_call("read_text_file");
        session.input_revision = 1;
        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut req = crate::permission_tools::build_permission_request(
            &crate::chat::ToolCall {
                id: "call".into(),
                name: crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME.into(),
                arguments_json: serde_json::json!({
                    "items": [{
                        "item_id": "call",
                        "tool_name": "read_current_screen",
                        "exact_input": {"display": "main"},
                        "suggested_max_uses": 1,
                        "reason": "Inspect"
                    }]
                })
                .to_string(),
            },
            &registry,
            "req-1".into(),
            1,
            "2026-11-17T00:00:00Z".into(),
        )
        .unwrap();
        req.state = PermissionRequestState::Denied;
        session.permission_requests.push(req);
        session.permission_decisions.push(projection);

        session.conversation[0].data_envelope = Some(
            crate::proposal_review::provenance::tests::label("assistant", "model"),
        );
        // The original invocation retains its feedback after a reload.
        let encoded = session.encode_json_for_storage().unwrap();
        let reloaded = crate::session::PersistedAgentSession::decode_json(&encoded).unwrap();
        let (content, status) = refusal(&reloaded, "req-1", "call").expect("refusal content");
        assert_eq!(status, ToolStatus::Denied);
        assert_eq!(
            content.review_feedback.as_deref(),
            Some("Verify which window is active")
        );
        let mut reloaded = reloaded;
        reloaded.released_permission_call = Some(Box::new(crate::session::AwaitingPermission {
            request_id: "req-1".into(),
            tool_call_id: "equivalent".into(),
            equivalent_item_id: Some("call".into()),
            ..Default::default()
        }));
        let (equivalent, status) = refusal(&reloaded, "req-1", "equivalent").unwrap();
        assert_eq!(status, ToolStatus::Denied);
        assert!(equivalent.review_feedback.is_none());
        assert!(equivalent.text().contains("reason_code=exceeds_task"));
        let text = content.text();
        assert!(!text.contains("Verify which window is active"));
        assert!(text.contains("reason_code=exceeds_task"));
        assert!(text.contains(ApprovalReasonCode::ExceedsTask.guidance()));
        assert!(
            !text.contains(raw_secret_reviewer_text),
            "raw reviewer text must never be written into persisted tool result"
        );
        let mut local = decided_event.clone();
        local.decision_source = PermissionDecisionSource::AutomaticReview {
            delegation_id: "del-1".into(),
            delegation_revision: 1,
            reviews: vec![],
            failures: vec![crate::dynamic_run::SystemPermissionDecisionEvidence {
                item_id: "call".into(),
                candidate_id: Some("local".into()),
                reason_code: "approval_repeat_limit".into(),
                reason: crate::approval_review::denial::LIMIT_REASON.into(),
            }],
            goal_binding: None,
        };
        session.permission_decisions[0] = PermissionDecisionProjection::from_event(&local).unwrap();
        let (content, status) = refusal(&session, "req-1", "call").unwrap();
        assert_eq!(status, ToolStatus::NotExecuted);
        assert_eq!(content.text(), crate::approval_review::denial::LIMIT_REASON);
        assert!(content.review_feedback.is_none());
    }

    #[test]
    fn shared_five_step_ui_wait_gate_enforces_same_device_dependency_and_allows_independent_reads()
    {
        use crate::chat::ToolCall;
        use crate::session::{PriorUiWriteState, PriorUiWriteTarget};
        use desk_agent_protocol::AgentScope;

        let wait_call = |id: &str, device: Option<&str>| ToolCall {
            id: id.into(),
            name: crate::tool_names::INSPECT_DESKTOP_UI.into(),
            arguments_json: match device {
                Some(dev) => {
                    serde_json::json!({"target_ref": dev, "wait": {"kind": "unique_match"}})
                        .to_string()
                }
                None => serde_json::json!({"wait": {"kind": "unique_match"}}).to_string(),
            },
        };
        let ui_write = |id: &str| ToolCall {
            id: id.into(),
            name: "execute_ui_actions".into(),
            arguments_json: "{}".into(),
        };
        let plain_read = |id: &str| ToolCall {
            id: id.into(),
            name: "inspect_desktop_session".into(),
            arguments_json: "{}".into(),
        };

        let mut single_device = PersistedAgentSession::new(
            "conv",
            "actor",
            "dev-a",
            1,
            AgentScope {
                granted: vec![],
                expires_at: None,
                policy_name: None,
            },
            "2026-12-09T00:00:00Z",
        );

        let mut mint_id = 0;
        let mut mint = || {
            mint_id += 1;
            format!("m-{mint_id}")
        };

        // 1. call_index == 0 independent wait_read -> allowed
        let calls_first = vec![wait_call("r0", None)];
        assert!(
            !should_skip_dependent_ui_wait(
                &mut single_device,
                &calls_first,
                0,
                &calls_first[0],
                &[],
                None,
                &mut mint,
                None,
                &mut NullTurnSink,
            )
            .unwrap()
        );

        // 2. [plain_read, wait_read] -> allowed
        let calls_plain = vec![plain_read("p0"), wait_call("r1", None)];
        assert!(
            !should_skip_dependent_ui_wait(
                &mut single_device,
                &calls_plain,
                1,
                &calls_plain[1],
                &[],
                None,
                &mut mint,
                None,
                &mut NullTurnSink,
            )
            .unwrap()
        );

        // 3. [ui_write(dev-a, executed=false, paused=true), wait_read(dev-b)] -> allowed
        let mut multi_device = single_device.clone();
        multi_device.device_id.clear();
        multi_device.surface = crate::session::AgentSessionSurface::AiAgent;
        multi_device.input_revision = 1;
        multi_device
            .bind_agent_request_targets(vec!["dev-a".into(), "dev-b".into()])
            .unwrap();
        let ref_b = multi_device
            .agent_request_targets()
            .unwrap()
            .iter()
            .find(|t| t.device_id == "dev-b")
            .unwrap()
            .reference
            .clone();
        let calls_cross = vec![ui_write("w-a"), wait_call("r-b", Some(&ref_b))];
        let cross_writes = vec![PriorUiWriteState {
            call_id: "w-a".into(),
            target: PriorUiWriteTarget::Resolved("dev-a".into()),
            executed: false,
            paused_for_permission: true,
            needs_replan: false,
        }];
        assert!(
            !should_skip_dependent_ui_wait(
                &mut multi_device,
                &calls_cross,
                1,
                &calls_cross[1],
                &cross_writes,
                None,
                &mut mint,
                None,
                &mut NullTurnSink,
            )
            .unwrap()
        );

        // 4. [ui_write(Unknown, executed=false), wait_read(dev-b)] -> skipped conservatively
        let unknown_writes = vec![PriorUiWriteState {
            call_id: "w-a".into(),
            target: PriorUiWriteTarget::Unknown,
            executed: false,
            paused_for_permission: false,
            needs_replan: false,
        }];
        let mut skipped_unknown = multi_device.clone();
        assert!(
            should_skip_dependent_ui_wait(
                &mut skipped_unknown,
                &calls_cross,
                1,
                &calls_cross[1],
                &unknown_writes,
                None,
                &mut mint,
                None,
                &mut NullTurnSink,
            )
            .unwrap()
        );
        let msg = skipped_unknown.conversation.last().unwrap();
        assert_eq!(msg.tool_status, Some(ToolStatus::Skipped));
        assert_eq!(msg.text, DEPENDENT_WAIT_SKIPPED);

        // 5. [ui_write(dev-a, executed=false), wait_read(dev-a)] -> skipped conservatively
        let calls_same = vec![ui_write("w-a"), wait_call("r-a", None)];
        let same_failed = vec![PriorUiWriteState {
            call_id: "w-a".into(),
            target: PriorUiWriteTarget::Resolved("dev-a".into()),
            executed: false,
            paused_for_permission: false,
            needs_replan: false,
        }];
        let mut skipped_same = single_device.clone();
        assert!(
            should_skip_dependent_ui_wait(
                &mut skipped_same,
                &calls_same,
                1,
                &calls_same[1],
                &same_failed,
                None,
                &mut mint,
                None,
                &mut NullTurnSink,
            )
            .unwrap()
        );
        assert_eq!(
            skipped_same.conversation.last().unwrap().tool_status,
            Some(ToolStatus::Skipped)
        );

        // 6. [ui_write(dev-a, executed=true), wait_read(dev-a)] -> allowed
        for needs_replan in [false, true] {
            let same_ok = vec![PriorUiWriteState {
                call_id: "w-a".into(),
                target: PriorUiWriteTarget::Resolved("dev-a".into()),
                executed: true,
                paused_for_permission: false,
                needs_replan,
            }];
            assert!(
                !should_skip_dependent_ui_wait(
                    &mut single_device,
                    &calls_same,
                    1,
                    &calls_same[1],
                    &same_ok,
                    None,
                    &mut mint,
                    None,
                    &mut NullTurnSink,
                )
                .unwrap()
            );
        }
    }
}
