//! Separate preparation, model exchange and tool acceptance polls.
use super::*;
use crate::model_observability::protocol_correction::{
    PendingProtocolCorrection, ProtocolCorrectionCheck, ProtocolCorrectionReason,
};
use std::{future::Future, pin::Pin};

pub(super) struct LoopState<M> {
    pub mint: M,
    pub repeats: repeat::Counts,
    pub compression_attempted: HashSet<String>,
    pub projection_rebuilds: u8,
    pub pressure_release_step: Option<u32>,
    pub pending_protocol_correction: Option<PendingProtocolCorrection>,
    pub completion_protocol_retries: u8,
    pub empty_end_turn_retries: u8,
    pub truncated_turn_retries: u8,
    pub invalid_tool_argument_retries: u8,
    pub goal_correction_attempted: bool,
    pub required_tool_choice_rejected: bool,
    pub context_limit_fallback_budget: Option<usize>,
    pub context_limit_retried_this_step: bool,
    pub physical_model_attempt: u32,
    /// Tools whose exact-input mismatch was already explained in this turn.
    pub exact_mismatch_hinted: HashSet<String>,
    /// Deliveries settled by a call of the current tool-call group, to be
    /// acknowledged once every result of the group is saved.
    pub deferred_acks: Vec<String>,
    pub pending_wait_ends: crate::model_observability::permission::PendingWaitEnds,
    pub last_policy_key: Option<crate::model_context::ContextPolicyKey>,
}

enum PhaseResult<F> {
    Ready(F),
    Complete(Option<LoopOutcome>),
}

/// Returns a permit only when the sole `Pending` message in the conversation
/// is the latest `User` message.
pub(crate) fn active_pending_input_permit(
    session: &PersistedAgentSession,
) -> Option<crate::seam::SpeculativeCurrentInputPermit> {
    let mut pending_iter = session
        .conversation
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.safety_review_status == Some(crate::chat::MessageSafetyReviewStatus::Pending)
        });
    let (pending_pos, pending_msg) = pending_iter.next()?;
    if pending_iter.next().is_some() {
        return None;
    }
    let last_user_pos = session
        .conversation
        .iter()
        .rposition(|message| message.role == ChatRole::User)?;
    if pending_pos != last_user_pos {
        return None;
    }
    Some(crate::seam::SpeculativeCurrentInputPermit {
        message_id: pending_msg.message_id.clone(),
        input_revision: session.input_revision,
        lease_token: session.lease_token.to_string(),
    })
}

pub(super) fn clear_pending_safety_status(session: &mut PersistedAgentSession, message_id: &str) {
    if let Some(message) = session.conversation.iter_mut().find(|message| {
        message.message_id == message_id
            && message.safety_review_status == Some(crate::chat::MessageSafetyReviewStatus::Pending)
    }) {
        message.safety_review_status = None;
    }
}

pub(super) fn finish_speculative_input_abort(
    session: &mut PersistedAgentSession,
    abort: SpeculativeAbortOutcome,
    sink: &mut dyn TurnSink,
) -> LoopOutcome {
    let kind = match &abort {
        SpeculativeAbortOutcome::Rejected { decision } => {
            crate::chat::SafetyRetractionKind::from_decision(*decision)
                .unwrap_or(crate::chat::SafetyRetractionKind::PolicyBlocked)
        }
        SpeculativeAbortOutcome::Unavailable(_) => {
            crate::chat::SafetyRetractionKind::SafetyUnavailable
        }
    };
    if let Some(permit) = active_pending_input_permit(session)
        && let Some(message) = session
            .conversation
            .iter_mut()
            .find(|message| message.message_id == permit.message_id)
    {
        crate::content_safety::retract_message_in_place(message, kind);
    }
    match abort {
        SpeculativeAbortOutcome::Rejected { decision } => {
            sink.on_turn_retracted(retraction_reason(decision), Some(content_blocked_error()));
            LoopOutcome::ContentRejected(decision)
        }
        SpeculativeAbortOutcome::Unavailable(err) => {
            sink.on_turn_retracted(StreamRetractionReason::SafetyUnavailable, Some(err.clone()));
            LoopOutcome::ContentSafetyUnavailable(err)
        }
    }
}
pub(super) type ToolPhase<'a> =
    Pin<Box<dyn Future<Output = Result<Option<LoopOutcome>, AgentError>> + 'a>>;
type ModelPhase<'a> =
    Pin<Box<dyn Future<Output = Result<PhaseResult<ToolPhase<'a>>, AgentError>> + 'a>>;

type ContextPhase<'a> =
    Pin<Box<dyn Future<Output = Result<PhaseResult<ModelPhase<'a>>, AgentError>> + 'a>>;
type PromptPhase<'a> =
    Pin<Box<dyn Future<Output = Result<PhaseResult<RuntimePhase<'a>>, AgentError>> + 'a>>;

type RuntimePhase<'a> =
    Pin<Box<dyn Future<Output = Result<PhaseResult<ContextPhase<'a>>, AgentError>> + 'a>>;

pub(super) fn sync_history_spec(
    request: &mut ModelRequest,
    registry: &[RegisteredTool],
    expose: bool,
) -> bool {
    let name = crate::tool_names::CONVERSATION_LOAD_HISTORY;
    let present = request.tools.iter().any(|spec| spec.name == name);
    if !expose {
        request.tools.retain(|spec| spec.name != name);
        return present;
    }
    if !present && let Some(tool) = registry.iter().find(|t| t.name() == name) {
        request.tools.push(tool.spec.clone());
        request.tools.sort_by(|a, b| a.name.cmp(&b.name));
        return true;
    }
    false
}

/// Keep the dispatch definitions native and charge only the advertised copy.
pub(super) fn sync_history_tool(
    request: &mut ModelRequest,
    owned_exposed: &mut Vec<RegisteredTool>,
    registry: &[RegisteredTool],
    needs_history: bool,
    can_load: bool,
    tool_spec_bytes: usize,
) -> Result<usize, AgentError> {
    let history_tool_name = crate::tool_names::CONVERSATION_LOAD_HISTORY;
    let expose = needs_history && can_load;
    let tools_changed = sync_history_spec(request, registry, expose);
    if !expose {
        owned_exposed.retain(|tool| tool.name() != history_tool_name);
    } else if !owned_exposed
        .iter()
        .any(|tool| tool.name() == history_tool_name)
        && let Some(history_tool) = registry
            .iter()
            .find(|tool| tool.name() == history_tool_name)
    {
        owned_exposed.push(history_tool.clone());
        owned_exposed.sort_by(|a, b| a.name().cmp(b.name()));
    }
    Ok(if tools_changed {
        let mut tools = request.tools.clone();
        crate::ui_model_ids::project_outbound_tools(&mut tools, &request.custom_redaction);
        crate::token_estimate::estimate_serialized_tokens(&tools).ok_or_else(|| {
            model_context_error(crate::model_context::ModelContextError::ContextCostOverflow)
        })?
    } else {
        tool_spec_bytes
    })
}

pub(super) async fn run_iteration<M: FnMut() -> String>(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    turn_id: &str,
    sink: &mut dyn TurnSink,
    state: &mut LoopState<M>,
) -> Result<Option<LoopOutcome>, AgentError> {
    let prompt =
        match crate::future::boxed(|| prepare_iteration(deps, session, turn_id, sink, state))
            .await?
        {
            PhaseResult::Complete(outcome) => return Ok(outcome),
            PhaseResult::Ready(prompt) => prompt,
        };
    let runtime = match prompt.await? {
        PhaseResult::Complete(outcome) => return Ok(outcome),
        PhaseResult::Ready(runtime) => runtime,
    };
    let context = match runtime.await? {
        PhaseResult::Complete(outcome) => return Ok(outcome),
        PhaseResult::Ready(context) => context,
    };
    let model = match context.await? {
        PhaseResult::Complete(outcome) => return Ok(outcome),
        PhaseResult::Ready(model) => model,
    };
    let tools = match model.await? {
        PhaseResult::Complete(outcome) => return Ok(outcome),
        PhaseResult::Ready(tools) => tools,
    };
    tools.await
}

async fn prepare_iteration<'a, 'd: 'a, M: FnMut() -> String + 'a>(
    deps: &'a LoopDeps<'d>,
    session: &'a mut PersistedAgentSession,
    turn_id: &'a str,
    sink: &'a mut dyn TurnSink,
    state: &'a mut LoopState<M>,
) -> Result<PhaseResult<PromptPhase<'a>>, AgentError> {
    prepare_iteration_phase(deps, session, turn_id, sink, state).await
}

fn prepare_iteration_phase<'a, 'd: 'a, M: FnMut() -> String + 'a>(
    deps: &'a LoopDeps<'d>,
    session: &'a mut PersistedAgentSession,
    turn_id: &'a str,
    sink: &'a mut dyn TurnSink,
    state: &'a mut LoopState<M>,
) -> Pin<Box<dyn Future<Output = Result<PhaseResult<PromptPhase<'a>>, AgentError>> + 'a>> {
    let mut inputs = Some(Box::new((deps, session, turn_id, sink, state)));
    crate::future::phase(|| {
        prepare_iteration_inner(inputs.take().expect("immediate phase factory"))
    })
}

fn exhausted_turn<M>(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    state: &LoopState<M>,
) -> Option<LoopOutcome> {
    if session.turn_step_budget_exhausted(deps.max_steps_per_turn)
        || (session.surface == AgentSessionSurface::AiAgent
            && session.focus_epoch.step_budget_exhausted())
    {
        if session.trigger_origin == TriggerOrigin::GoalContinuation
            && state.pending_protocol_correction.is_none()
            && !state.goal_correction_attempted
            && !crate::goal_continuation::unresolved_work(session)
            && !crate::goal_continuation::pending_approval(session)
            && session.subagent_wait.is_none()
        {
            return Some(LoopOutcome::GoalYielded);
        }
        return Some(LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget));
    }
    None
}

fn step_capabilities(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
) -> Option<Vec<crate::capability_availability::CapabilityAvailability>> {
    let mut step_inventory = deps.capability_inventory.map(|items| items.to_vec());
    if session.agent_role.workbench_id().is_some()
        && let Some((inventory, providers)) = step_inventory.as_mut().zip(deps.provider_registry)
    {
        inventory.retain(|item| {
            providers
                .capability_for_tool(&item.tool_name)
                .is_some_and(|capability| {
                    session
                        .agent_role
                        .allows_effect(ToolEffect::from_capability_effect(capability.wire.effect))
                })
        });
    }
    if session.uses_request_device_tools()
        && let Some((inventory, providers)) = step_inventory.as_mut().zip(deps.provider_registry)
    {
        // Device capabilities are projected from each admitted target below;
        // stale `loaded_tool_names` are pruned once `selected_reads` and
        // `eligible_deferred_builtins` are resolved.
        inventory.retain(|item| {
            providers
                .capability_for_tool(&item.tool_name)
                .is_some_and(|capability| {
                    capability.wire.execution_locality
                        == desk_agent_protocol::capability_provider::ExecutionLocality::Central
                })
        });
    }
    step_inventory
}

#[allow(clippy::type_complexity)]
async fn prepare_iteration_inner<'a, 'd: 'a, M: FnMut() -> String + 'a>(
    inputs: Box<(
        &'a LoopDeps<'d>,
        &'a mut PersistedAgentSession,
        &'a str,
        &'a mut dyn TurnSink,
        &'a mut LoopState<M>,
    )>,
) -> Result<PhaseResult<PromptPhase<'a>>, AgentError> {
    let (deps, session, turn_id, sink, state) = *inputs;
    if let Some(outcome) = exhausted_turn(deps, session, state) {
        return Ok(PhaseResult::Complete(Some(outcome)));
    }
    if let Some(current_input_revision) = input_revision_advanced(deps, session).await? {
        return Ok(PhaseResult::Complete(Some(LoopOutcome::Superseded {
            previous_input_revision: session.input_revision,
            current_input_revision,
        })));
    }

    if crate::ai_agent::data_access::retained_context_eligible(session) {
        agent_data::fresh_access(deps, session, current_unix_ms(deps.clock)?).await?;
    }

    let first = state.physical_model_attempt == 0;

    let disclosure_enabled = session.surface == AgentSessionSurface::AiAgent
        && deps.provider_registry.is_some()
        && deps.capability_inventory.is_some();
    if disclosure_enabled
        && session.capability_disclosure.focus_input_revision != session.input_revision
    {
        session
            .capability_disclosure
            .reset_for_input(session.input_revision);
    }
    let authority = if disclosure_enabled {
        deps.tools.current_grant_disclosure().await?
    } else {
        None
    };
    let mut step_inventory = step_capabilities(deps, session);
    if let Some((snapshot, inventory)) = authority.as_ref().zip(step_inventory.as_mut()) {
        snapshot.narrow_inventory(
            deps.provider_registry.expect("disclosure registry"),
            inventory,
        );
    }
    let authority_grants = authority.as_ref().map(|snapshot| {
        snapshot.subject_grants(
            session,
            deps.provider_registry.expect("disclosure registry"),
        )
    });
    let projection_now = if authority.is_some() {
        current_unix_ms(deps.clock)?
    } else {
        0
    };
    let authority_names =
        authority
            .as_ref()
            .zip(authority_grants.as_ref())
            .map(|(snapshot, grants)| {
                crate::grant_disclosure::active_tool_names(
                    grants,
                    session,
                    projection_now,
                    snapshot.readiness_revision,
                )
            });
    let planning_goal = if session.surface == AgentSessionSurface::AiAgent
        && session.agent_role.is_main()
        && (session.trigger_origin == TriggerOrigin::User
            || crate::owner_question::planning_reply(session))
    {
        deps.session_seam
            .load_goal_for_planning(session)
            .await?
            .map(Box::new)
    } else {
        None
    };
    let latest_completed_goal = if session.surface == AgentSessionSurface::AiAgent
        && session.agent_role.is_main()
        && session.trigger_origin == TriggerOrigin::User
        && planning_goal.is_none()
    {
        deps.session_seam
            .load_latest_completed_goal(session)
            .await?
            .map(Box::new)
    } else {
        None
    };

    let data_access = if crate::ai_agent::data_access::eligible_origin(session) {
        deps.session_seam
            .agent_data_access(session, current_unix_ms(deps.clock)?)
            .await?
    } else {
        None
    };
    let mut callable_registry = deps
        .registry
        .iter()
        .filter(|tool| {
            !crate::ai_agent::data_tools::is_data_tool(tool.name())
                && !crate::ai_agent::data_tools::is_data_effect(tool.effect)
        })
        .cloned()
        .collect::<Vec<_>>();
    if let Some(access) = &data_access {
        access.validate().map_err(crate::subagent::invalid)?;
        callable_registry.extend(crate::ai_agent::data_tools::for_session(
            session,
            &access.settings,
            deps.session_seam.memory().is_some(),
            deps.session_seam.memory_mutation().is_some(),
            deps.session_seam.conversation_search().is_some(),
            current_unix_ms(deps.clock)?,
        ));
    }
    if let Some(tool) =
        crate::external_tools::read_tool(&deps.tools.external_issue_access(session).await?)?
    {
        callable_registry.push(tool);
    }
    if let Some(tool) = crate::issue_reply::tool(&deps.tools.issue_reply_access(session).await?)? {
        callable_registry.push(tool);
    }
    let skill_catalog: Box<crate::skills::SkillCatalog> = if session.surface
        == AgentSessionSurface::AiAgent
        && deps.model.command_completion_event_id().is_none()
    {
        session.skills.reset_for_input(session.input_revision);
        if session.skills.has_pending_fork()
            && let Some(outcome) = crate::future::phase(|| {
                super::dispatch_skill_forks(deps, session, None, (state.mint)())
            })
            .await?
        {
            return Ok(PhaseResult::Complete(Some(outcome)));
        }
        let request = crate::skills::catalog_request(session);
        let mut catalog =
            crate::future::phase(|| deps.session_seam.skill_catalog(session, &request)).await?;
        if !crate::openui::supports_display(session) {
            catalog.disabled_bundled.push("openui".to_owned());
        }
        callable_registry.push(session.skills.tool(session.input_revision, &catalog));
        Box::new(catalog)
    } else {
        Box::default()
    };
    let mut exposed = exposed_for_session(&callable_registry, session);
    if deps.session_seam.subagents(session).is_none() {
        exposed.retain(|tool| crate::subagent::tools::effect(tool.name()).is_none());
    }
    let has_personal_ai_skill = skill_catalog.stored.iter().any(|entry| {
        entry.scope == desk_agent_protocol::ai_agent::skill::SkillScope::Personal
            && entry.origin == desk_agent_protocol::ai_agent::skill::SkillOrigin::AiAuthored
    });
    if !has_personal_ai_skill {
        exposed.retain(|tool| tool.name() != crate::tool_names::SKILL_PROPOSE_REMOVAL);
    }
    let can_cancel_schedule = session.scheduled_self_management()
        || session.ui_references.has_prefix("sc")
        || session.conversation.iter().any(|message| {
            message.data_envelope.as_ref().is_some_and(|label| {
                label.provenance.source_tool_name
                    == crate::model_message_labels::ServerResultSource::ScheduleQuery.as_str()
            })
        });
    if !can_cancel_schedule {
        exposed.retain(|tool| tool.name() != crate::tool_names::SCHEDULE_CANCEL);
    }
    let policy_read_names = if planning_goal.is_some() {
        Vec::new()
    } else if let Some(snapshot) = &authority {
        exposed
            .iter()
            .filter(|tool| {
                tool.effect == ToolEffect::ReadOnly
                    && step_inventory.as_deref().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item.tool_name == tool.name() && item.callable())
                    })
                    && deps
                        .provider_registry
                        .and_then(|r| r.capability_for_tool(tool.name()))
                        .is_some_and(|capability| {
                            crate::capability_risk::classify_provider_descriptor_floor(
                                capability.wire.effect,
                                &capability.wire.data_policy,
                            ) == desk_agent_protocol::capability_grant::CapabilityRiskTier::R0
                                || tool.has_device_capability(&snapshot.policy_read_capabilities)
                        })
            })
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if let Some(names) = &authority_names {
        exposed.retain(|tool| {
            let Some(capability) = deps
                .provider_registry
                .and_then(|r| r.capability_for_tool(tool.name()))
            else {
                return true;
            };
            if capability.wire.execution_locality
                != desk_agent_protocol::capability_provider::ExecutionLocality::Central
                && !authority.as_ref().is_some_and(|snapshot| {
                    tool.has_device_capability(&snapshot.ready_capabilities)
                })
            {
                return false;
            }
            // Frozen tasks derive per-call grants at dispatch. Current
            // readiness still applies; task admission remains authoritative.
            if session.trigger_origin == crate::session::TriggerOrigin::ScheduledTask {
                return true;
            }
            // A loaded tool without a grant stays callable: the call itself
            // becomes the approval request.
            let directory_tree_read = crate::file_model_input::is_directory_tree_read(tool.name())
                && session.file_scope.records().iter().any(|record| {
                    record.device_id == session.device_id
                        && record.state == crate::file_scope::DirectoryConsentState::Approved
                });
            names.contains(tool.name())
                || (session
                    .capability_disclosure
                    .loaded_tool_names
                    .iter()
                    .any(|name| name == tool.name())
                    && (session.trigger_origin.uses_call_time_approval()
                        || policy_read_names.iter().any(|name| name == tool.name())
                        || directory_tree_read))
        });
    }
    if planning_goal.is_some() {
        // A stopped goal's user turn is only for clarification or a new
        // owner-reviewed goal proposal. It cannot perform device actions.
        exposed.retain(|tool| {
            matches!(
                tool.effect,
                ToolEffect::GoalOpenPlanning
                    | ToolEffect::ConversationHistory
                    | ToolEffect::AgentHistory
                    | ToolEffect::MemoryQuery
                    | ToolEffect::MemoryWrite
                    | ToolEffect::RunProjection
            )
        });
    }
    let adjustment = session
        .owner_question
        .as_ref()
        .is_some_and(|w| w.needs_adjustment);
    let goal_control_only = !adjustment
        && session.trigger_origin == TriggerOrigin::GoalContinuation
        && (state.goal_correction_attempted
            || deps
                .max_steps_per_turn
                .saturating_sub(session.current_turn_steps)
                <= 2
            || crate::focus_epoch::MAX_FOCUS_EPOCH_STEPS
                .saturating_sub(session.focus_epoch.steps_used)
                <= 2);
    if goal_control_only {
        exposed.retain(|tool| tool.effect == ToolEffect::GoalControl);
        if exposed.is_empty() {
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "goal control tool is unavailable for the claimed segment".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            });
        }
    }
    if session.uses_request_device_tools() {
        exposed.retain(|tool| {
            !deps
                .provider_registry
                .and_then(|registry| registry.capability_for_tool(tool.name()))
                .is_some_and(|descriptor| {
                    descriptor.target_binding
                        == crate::provider_registry::TargetBinding::RequestDevice
                })
        });
    }
    // The model can consume the preceding screenshot in this request.
    // Only targeting in the screenshot-producing batch is fenced below.
    let request_devices = if session.uses_request_device_tools()
        && !session.has_admitted_targetless_input()
        && deps.model.command_completion_event_id().is_none()
    {
        crate::future::boxed(|| deps.tools.request_devices(session)).await?
    } else {
        Vec::new()
    };
    let devices_changed = if !request_devices.is_empty() {
        let source_instance_id = session
            .agent_data
            .as_ref()
            .and_then(|data| data.source_instance_id.as_deref());
        session
            .ui_references
            .observe_request_devices(&request_devices, source_instance_id)?
    } else {
        false
    };
    let allow_device_reads = !goal_control_only
        && planning_goal.is_none()
        && crate::request_devices::accepts_device_reads(session);
    let terminal_input_selected = deps
        .tools
        .original_read_context()
        .is_some_and(|selection| !selection.terminal_outputs.is_empty());
    let prepare_terminal = terminal_input_selected
        && first
        && matches!(
            session.trigger_origin,
            TriggerOrigin::User | TriggerOrigin::PermissionDecision
        );
    let mut selected_reads = if allow_device_reads
        || (prepare_terminal && crate::request_devices::accepts_device_reads(session))
    {
        crate::request_devices::read_tools(
            &request_devices,
            session,
            deps.provider_registry
                .unwrap_or_else(|| crate::ai_agent::ai_agent_provider_registry_ref()),
            deps.model.supports_image_input(),
            deps.tools.original_read_context(),
        )
    } else {
        Vec::new()
    };
    if !allow_device_reads {
        // A goal may consume the owner's material without making any other
        // device tool available to its planning model.
        selected_reads.retain(|(tool, _)| tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT);
    }
    if let Some(inventory) = step_inventory.as_mut() {
        for (tool, _) in &selected_reads {
            let providers = deps
                .provider_registry
                .expect("selected reads have a Provider inventory");
            let descriptor = providers
                .capability_for_tool(tool.name())
                .expect("selected read is registered");
            let provider = providers
                .provider_for_capability(&descriptor.wire.capability_id)
                .expect("selected read has a Provider");
            inventory.push(crate::capability_availability::CapabilityAvailability {
                provider_id: provider.wire.provider_id.clone(),
                capability_id: descriptor.wire.capability_id.clone(),
                tool_name: tool.name().into(),
                compiled: true,
                enabled: true,
                connected: true,
                ready: true,
                reason: None,
            });
        }
    }
    // Selected-device tools without a grant stay callable: the host answers
    // a call without a matching grant with a call-time proposal.
    for (tool, callable) in &selected_reads {
        exposed.retain(|candidate| candidate.name() != tool.name());
        if *callable || session.trigger_origin.uses_call_time_approval() {
            exposed.push(tool);
        }
    }
    let selected_directory = (!goal_control_only && planning_goal.is_none())
        .then(|| crate::directory_tools::selected_tool(session, &request_devices))
        .flatten();
    if session.uses_request_device_tools() {
        exposed.retain(|candidate| candidate.name() != crate::tool_names::DIRECTORY_REQUEST);
    }
    if let Some(tool) = &selected_directory {
        exposed.push(tool);
    }
    // A load earlier in the batch may already have promoted a pending name.
    // Recheck current eligibility without ever expanding the issuing request.
    let mut unadvertised = HashSet::new();
    let mut resume_recovered = HashSet::new();
    let mut recoverable = Vec::<RegisteredTool>::new();
    let released_tool = session
        .released_permission_call
        .as_ref()
        .and_then(|released| {
            let issuing = session.marker_issuing_index(released)?;
            let mut names = Vec::new();
            for call in &session.conversation[issuing].tool_calls {
                if session.unadvertised_call_ids.contains(&call.id) {
                    unadvertised.insert(call.name.clone());
                    if (call.id == released.tool_call_id
                        || released.pending_call_ids.contains(&call.id))
                        && session
                            .capability_disclosure
                            .recovered_call_ids
                            .contains(&call.id)
                    {
                        resume_recovered.insert(call.name.clone());
                    }
                    continue;
                }
                if (call.id == released.tool_call_id
                    || released.pending_call_ids.contains(&call.id))
                    && !names.contains(&call.name)
                {
                    names.push(call.name.clone());
                }
            }
            Some(names)
        });
    let defer_builtins = disclosure_enabled
        && !adjustment
        && !goal_control_only
        && planning_goal.is_none()
        && exposed
            .iter()
            .any(|tool| tool.effect == ToolEffect::CapabilityDiscovery);
    let eligible_deferred_builtins: Vec<RegisteredTool> = if defer_builtins {
        exposed
            .iter()
            .filter(|tool| crate::capability_disclosure::is_deferrable_builtin_tool(tool.name()))
            .map(|tool| (*tool).clone())
            .collect()
    } else {
        Vec::new()
    };
    if disclosure_enabled {
        session
            .capability_disclosure
            .loaded_tool_names
            .retain(|name| {
                step_inventory
                    .as_deref()
                    .is_some_and(|items| items.iter().any(|item| item.tool_name == *name))
                    || eligible_deferred_builtins
                        .iter()
                        .any(|tool| tool.name() == name)
            });
    }
    if defer_builtins {
        let active_delegation = session.trigger_origin == TriggerOrigin::SubAgentCompletion
            || session.subagent_wait.is_some()
            || session.ui_references.has_prefix("ag")
            || session.ui_references.has_prefix("task")
            || session.agent_role.workbench_id().is_some()
            || session.conversation.iter().any(|message| {
                crate::subagent::model_ids::is_receipt(message)
                    || crate::subagent::model_ids::is_runtime(message)
            });
        let planning_goal_pin =
            planning_goal.is_some() || crate::owner_question::planning_reply(session);
        let self_managed_schedule = session.scheduled_self_management();
        exposed.retain(|tool| {
            let name = tool.name();
            if !crate::capability_disclosure::is_deferrable_builtin_tool(name) {
                return true;
            }
            let proactively_pinned = released_tool
                .as_deref()
                .is_some_and(|names| names.iter().any(|required| required == name))
                || (self_managed_schedule
                    && matches!(
                        name,
                        crate::tool_names::SCHEDULE_LIST | crate::tool_names::SCHEDULE_CANCEL
                    ))
                || (active_delegation && crate::subagent::tools::effect(name).is_some())
                || (planning_goal_pin && name == crate::tool_names::GOAL_REQUEST);
            let shown = proactively_pinned
                || session
                    .capability_disclosure
                    .loaded_tool_names
                    .iter()
                    .any(|loaded| loaded == name)
                || session
                    .capability_disclosure
                    .recent_events
                    .contains_key(name);
            if (!shown || resume_recovered.contains(name))
                && session.capability_disclosure.used_tool_names.contains(name)
            {
                recoverable.push((*tool).clone());
            }
            shown
        });
    }
    let mut raw_provider_exposed = exposed
        .iter()
        .filter(|tool| {
            deps.provider_registry
                .is_some_and(|registry| registry.capability_for_tool(tool.name()).is_some())
                && (!session.uses_request_device_tools()
                    || step_inventory.as_ref().is_none_or(|inventory| {
                        inventory.iter().any(|item| item.tool_name == tool.name())
                    }))
        })
        .map(|tool| (*tool).clone())
        .collect::<Vec<_>>();
    let inferred_permission_candidates =
        if planning_goal.is_none() && deps.capability_permission_candidates.is_empty() {
            deps.registry
                .iter()
                .filter(|tool| {
                    deps.provider_registry
                        .is_some_and(|registry| registry.capability_for_tool(tool.name()).is_some())
                        && !raw_provider_exposed
                            .iter()
                            .any(|exposed| exposed.name() == tool.name())
                        && step_inventory.as_deref().is_some_and(|inventory| {
                            inventory
                                .iter()
                                .any(|item| item.tool_name == tool.name() && item.callable())
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
    let mut permission_candidates = if planning_goal.is_some() {
        &[][..]
    } else if deps.capability_permission_candidates.is_empty() {
        inferred_permission_candidates.as_slice()
    } else {
        deps.capability_permission_candidates
    }
    .iter()
    .filter(|tool| session.agent_role.allows_effect(tool.effect))
    .cloned()
    .collect::<Vec<_>>();
    permission_candidates.extend(selected_reads.iter().map(|(tool, _)| tool.clone()));
    let tool_requirements =
        crate::model_capability::ModelRequirements::for_registered_tools(exposed.iter().copied());
    let completion_messages = if let Some(event_id) = deps.model.command_completion_event_id() {
        Some(
            project_command_completion(
                deps,
                session,
                event_id,
                Box::new(ModelRequest::text_only(
                    Vec::new(),
                    deps.response_format.clone(),
                )),
            )
            .await?
            .messages,
        )
    } else {
        None
    };
    let has_pending_owner_images = !session.pending_owner_images.is_empty()
        && deps.model.command_completion_event_id().is_none();
    let request_requirements = tool_requirements
        .union(crate::model_capability::ModelRequirements::for_messages(
            completion_messages
                .as_deref()
                .unwrap_or(&session.model_conversation()),
        ))
        .union(if has_pending_owner_images {
            crate::model_capability::ModelRequirements::IMAGE_INPUT
        } else {
            crate::model_capability::ModelRequirements::TEXT_ONLY
        });
    let mut pinned_context = match deps.model.context_policy(request_requirements).await {
        Ok(context) => context,
        Err(error)
            if has_pending_owner_images
                && error.error_code
                    == Some(
                        desk_utils::error::DeskErrorCode::AI_MODEL_IMAGE_INPUT_UNSUPPORTED.code(),
                    ) =>
        {
            // Clear queued owner images so subsequent text turns are not wedged
            // if the session switched to a text-only model after admission.
            session.pending_owner_images.clear();
            deps.session_seam.save(session).await?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    pinned_context.preserve_history = session.surface == AgentSessionSurface::AiAgent;
    pinned_context.ephemeral_input_limit_tokens = state.context_limit_fallback_budget;
    let mut definition_registry = callable_registry.clone();
    for (tool, callable) in &selected_reads {
        definition_registry.retain(|candidate| candidate.name() != tool.name());
        if *callable || session.trigger_origin.uses_call_time_approval() {
            definition_registry.push(tool.clone());
        }
    }

    if disclosure_enabled && let Some(providers) = deps.provider_registry {
        for name in &session.capability_disclosure.advertised_tool_names {
            if definition_registry
                .iter()
                .any(|candidate| candidate.name() == name)
            {
                continue;
            }
            if let Some(capability) = providers.capability_for_tool(name)
                && !(session.uses_request_device_tools()
                    && (crate::request_devices::selected_read_descriptor(capability)
                        || crate::request_devices::selected_action_descriptor(capability)))
            {
                definition_registry.push(capability.registered_tool());
            }
        }
    }
    if disclosure_enabled {
        let candidates = definition_registry
                .iter()
                .filter(|tool| {
                    deps.provider_registry
                        .is_some_and(|r| r.capability_for_tool(tool.name()).is_some())
                        && step_inventory.as_deref().is_some_and(|items| {
                            items.iter().any(|item| {
                                item.tool_name == tool.name() && item.compiled && item.enabled
                                && item.reason != Some(desk_agent_protocol::capability_provider::CapabilityBlockedReason::ModelIncompatible)
                            })
                        })
                        && (session.trigger_origin != crate::session::TriggerOrigin::ScheduledTask
                            || exposed
                                .iter()
                                .any(|candidate| candidate.name() == tool.name()))
                })
                .cloned()
                .collect::<Vec<_>>();
        // Only the calls of a released step must be defined: the step runs
        // them before calling the model. Every other callable tool is offered
        // within the byte budget, so approving a directory or many grants
        // cannot make the conversation fail; a tool left out is loaded by name.
        let required = released_tool.clone().unwrap_or_default();
        let callable = raw_provider_exposed
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>();
        // Grants only rank callable tools. A frozen task has no conversation
        // grants; its tools are what it was created with. Active owner-attached
        // context objects also promote their matching callable tool so they need
        // no extra `describe_tools` round-trip.
        let mut authorized =
            if session.trigger_origin == crate::session::TriggerOrigin::ScheduledTask {
                callable.clone()
            } else {
                callable
                    .iter()
                    .filter(|name| {
                        authority_names
                            .as_ref()
                            .is_some_and(|names| names.contains(*name))
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
        if let Some(providers) = deps.provider_registry {
            for attachment in session
                .context_attachments
                .iter()
                .filter(|att| att.state == crate::context_attachment::AttachmentState::Active)
            {
                if let Some(cap) = providers
                    .providers()
                    .flat_map(|p| p.capabilities.iter())
                    .find(|c| c.wire.capability_id == attachment.object_ref.source_capability_id)
                {
                    let tool_name = &cap.tool_spec.name;
                    if callable.iter().any(|c| c == tool_name)
                        && !authorized.iter().any(|a| a == tool_name)
                    {
                        authorized.push(tool_name.clone());
                    }
                }
            }
        }
        if let Some(collab_scope) = session.collaboration_execution_scope() {
            for tool_name in crate::collaboration_scope::proactive_tools(collab_scope) {
                if callable.iter().any(|c| c == tool_name)
                    && !authorized.iter().any(|a| a == tool_name)
                {
                    authorized.push((*tool_name).to_owned());
                }
            }
        }
        let extra_recent_names = eligible_deferred_builtins
            .iter()
            .map(|tool| tool.name())
            .collect::<Vec<_>>();
        let selected = session.capability_disclosure.select_definitions(
                &candidates,
                &required,
                &callable,
                &authorized,
                &extra_recent_names,
                released_tool.is_none(),
                pinned_context.max_context_tokens,
            ).map_err(|error| AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: format!("Provider definition byte budget exceeded: {error:?}; narrow the requested tools. Permissions are unchanged."),
                retryable: false, safe_for_model: true, error_code: None,
            })?;
        exposed.retain(|tool| {
            deps.provider_registry
                .is_none_or(|r| r.capability_for_tool(tool.name()).is_none())
        });
        exposed.extend(
            definition_registry
                .iter()
                .filter(|tool| selected.advertised.iter().any(|name| name == tool.name())),
        );
        // Only current, callable or requestable definitions can be reinstated.
        // Historical entries added solely for prefix stability carry no authority.
        if !adjustment && !goal_control_only && planning_goal.is_none() {
            recoverable.extend(
                definition_registry
                    .iter()
                    .filter(|tool| {
                        let name = tool.name();
                        session.capability_disclosure.used_tool_names.contains(name)
                            && (selected.budget_omitted.contains(name)
                                || resume_recovered.contains(name))
                            && step_inventory.as_deref().is_some_and(|items| {
                                items
                                    .iter()
                                    .any(|item| item.tool_name == name && item.callable())
                            })
                            && raw_provider_exposed
                                .iter()
                                .chain(&permission_candidates)
                                .any(|current| current.name() == name)
                            && deps
                                .provider_registry
                                .is_some_and(|r| r.capability_for_tool(name).is_some())
                    })
                    .cloned(),
            );
        }
        // Definition state participates in the same fenced session contract.
        deps.session_seam.save(session).await?;
    }
    if goal_control_only {
        // Capability disclosure can re-add Provider definitions after the
        // initial filter. The reserved final steps must remain control-only.
        exposed.retain(|tool| tool.effect == ToolEffect::GoalControl);
    }
    if planning_goal.is_some() {
        exposed.retain(|tool| {
            matches!(
                tool.effect,
                ToolEffect::GoalOpenPlanning
                    | ToolEffect::ConversationHistory
                    | ToolEffect::AgentHistory
                    | ToolEffect::MemoryQuery
                    | ToolEffect::MemoryWrite
                    | ToolEffect::RunProjection
            )
        });
    }

    let can_request_selected_command =
        crate::request_devices::can_request_command(session, &request_devices);
    let offered_command_tool = if !goal_control_only && planning_goal.is_none() {
        deps.provider_registry.and_then(|registry| {
            crate::request_devices::command_tool(session, &request_devices, registry)
        })
    } else {
        None
    };
    if let Some((tool, _)) = &offered_command_tool {
        exposed.retain(|candidate| candidate.name() != tool.name());
        recoverable.retain(|candidate| candidate.name() != tool.name());
        exposed.push(tool);
    }
    if adjustment {
        exposed.clear();
    }
    if !session.model_context_state.entries.iter().any(|entry| {
        entry.policy_key == pinned_context.key()
            && (entry.checkpoint.is_some() || entry.tools.needs_history())
    }) {
        let history = crate::tool_names::CONVERSATION_LOAD_HISTORY;
        exposed.retain(|tool| tool.name() != history);
        recoverable.retain(|tool| tool.name() != history);
    }
    let has_session_attachments = !session.owner_uploads.is_empty()
        || !session.visual_evidence.is_empty()
        || session.conversation.iter().any(|message| {
            message
                .raw_result
                .as_ref()
                .is_some_and(|result| !result.slots.is_empty())
                || message.attachment_read.is_some()
        })
        || session.ui_references.has_attachment_aliases();
    if terminal_input_selected {
        recoverable.retain(|tool| tool.name() != crate::tool_names::TERMINAL_READ_OUTPUT);
    }
    if !has_session_attachments {
        recoverable.retain(|tool| tool.name() != crate::tool_names::CONVERSATION_READ_ATTACHMENT);
        exposed.retain(|tool| tool.name() != crate::tool_names::CONVERSATION_READ_ATTACHMENT);
    }
    let require_tool_choice = goal_control_only;
    exposed.sort_by_key(|tool| tool.name());
    let tool_requirements =
        crate::model_capability::ModelRequirements::for_registered_tools(exposed.iter().copied());
    // An approval resume first continues the step it released; the model is
    // called on the next iteration with every call's result and fresh
    // authority.
    if session.released_permission_call.is_some() {
        // Host-prepared reads never depend on model tool discovery.
        if let Some(released) = session.released_permission_call.as_ref()
            && terminal_input::owns(deps, &released.tool_call_id)
            && let Some(tool) = selected_reads
                .iter()
                .find(|(tool, callable)| {
                    tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT && *callable
                })
                .map(|(tool, _)| tool)
                .or_else(|| {
                    deps.registry.iter().find(|tool| {
                        !session.uses_request_device_tools()
                            && tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT
                            && tool.has_device_capability(&session.scope_snapshot.granted)
                    })
                })
            && !exposed
                .iter()
                .any(|tool| tool.name() == crate::tool_names::TERMINAL_READ_OUTPUT)
        {
            exposed.push(tool);
        }
        exposed.retain(|tool| !unadvertised.contains(tool.name()));
        exposed.extend(
            recoverable
                .iter()
                .filter(|tool| resume_recovered.contains(tool.name())),
        );
        let mut display_sink =
            crate::device_display::DisplaySink::from_session(sink, session, &request_devices, None);
        let outcome = crate::future::checked_boxed(|| {
            released_dispatch::run(
                deps,
                session,
                turn_id,
                released_dispatch::Continuation {
                    exposed: &exposed,
                    raw_provider_exposed: &raw_provider_exposed,
                    disclosure_enabled,
                    authority: &authority,
                    request_devices: &request_devices,
                    selected_reads: &selected_reads,
                    step_inventory: &step_inventory,
                    permission_candidates: &permission_candidates,
                    deferred_builtin_tools: &eligible_deferred_builtins,
                    pinned_context: &pinned_context,
                    skill_catalog: &skill_catalog,
                    planning_goal: &planning_goal,
                },
                state,
                &mut display_sink,
            )
        })
        .await?;
        return Ok(PhaseResult::Complete(outcome));
    }
    if prepare_terminal
        && let Some(outcome) = crate::future::phase(|| {
            terminal_input::prepare(
                deps,
                session,
                turn_id,
                &pinned_context.source_context_key,
                authority.as_ref(),
                step_inventory.as_deref(),
                &request_devices,
                &selected_reads,
                &permission_candidates,
                state,
                sink,
            )
        })
        .await?
    {
        return Ok(PhaseResult::Complete(Some(outcome)));
    }
    if terminal_input_selected {
        exposed.retain(|tool| tool.name() != crate::tool_names::TERMINAL_READ_OUTPUT);
        permission_candidates.retain(|tool| tool.name() != crate::tool_names::TERMINAL_READ_OUTPUT);
        raw_provider_exposed.retain(|tool| tool.name() != crate::tool_names::TERMINAL_READ_OUTPUT);
        if let Some(inventory) = &mut step_inventory {
            inventory.retain(|item| item.tool_name != crate::tool_names::TERMINAL_READ_OUTPUT);
        }
    }
    let missing = close_untracked_unanswered_calls(session)?;
    if !missing.is_empty() {
        // A defect left these calls open: report it to the host's error log
        // and continue with the recorded results.
        deps.session_seam
            .report_step_result_missing(&session.conversation_id, &missing);
        for id in &missing {
            finish_tool(session, id, false, sink);
        }
        deps.session_seam.save(session).await?;
    }
    if session.surface == crate::session::AgentSessionSurface::AiAgent
        && deps.model.command_completion_event_id().is_none()
        && deps
            .session_seam
            .project_input_snapshots(session, current_unix_ms(deps.clock)?)
            .await?
    {
        deps.session_seam.save(session).await?;
    }
    let specs = exposed
        .iter()
        .map(|tool| tool.spec.clone())
        .collect::<Vec<_>>();
    let owned_permission_candidates = permission_candidates;
    let owned_deferred_builtins = eligible_deferred_builtins;
    let mut owned_exposed = exposed.into_iter().cloned().collect::<Vec<_>>();
    if terminal_input_selected {
        selected_reads.retain(|(tool, _)| tool.name() != crate::tool_names::TERMINAL_READ_OUTPUT);
    }
    let prompt: PromptPhase<'a> = crate::future::phase(|| async move {
        let exposed = owned_exposed.iter().collect::<Vec<_>>();
        let permission_candidates = owned_permission_candidates.as_slice();
        let deferred_builtin_tools = owned_deferred_builtins.as_slice();
        let native = disclosure_enabled
            && deps.model.command_completion_event_id().is_none()
            && crate::native_tools::enabled(
                session,
                &pinned_context,
                exposed
                    .iter()
                    .any(|tool| tool.name() == crate::tool_names::DESCRIBE_TOOLS),
            );
        let search = native
            && pinned_context.wire_protocol
                == Some(crate::model_profile::WireProtocol::OpenAiResponses);
        let mut stable_system = Box::new(deps.system_prompt.clone());
        let disclosed_tools = exposed.iter().map(|tool| tool.name()).collect::<Vec<_>>();
        if deps.provider_registry.is_some() {
            crate::ai_agent::scope_disclosed_instructions(&mut stable_system, &disclosed_tools);
        }
        if session.agent_role.subagent().is_some()
            && deps.model.command_completion_event_id().is_none()
        {
            let text = format!(
                "{}\n\n{}",
                stable_system.text,
                crate::subagent::tools::SUBAGENT_INSTRUCTION
            );
            stable_system.rewrite_instructions(text);
        }
        let split_runtime = session.surface == AgentSessionSurface::AiAgent;
        let mut system_prompt = if split_runtime {
            Box::new(crate::runtime_context::take(&mut stable_system))
        } else {
            stable_system.clone()
        };

        let mut shown_directories = std::collections::BTreeSet::new();
        if session.surface == crate::session::AgentSessionSurface::AiAgent {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::server_text(
                    crate::ai_agent::current_time_prompt(current_unix_ms(deps.clock)?),
                ),
            );
            let (directory_scope, shown) = crate::directory_tools::scope_prompt_with_shown(
                session,
                current_unix_ms(deps.clock)?,
            );
            shown_directories = shown;
            if deps.model.command_completion_event_id().is_none() {
                crate::runtime_context::append(
                    &mut system_prompt,
                    &session.snapshot_prompt(current_unix_ms(deps.clock)?),
                );
            }
            crate::runtime_context::append(&mut system_prompt, &directory_scope);
        }
        if exposed
            .iter()
            .any(|tool| tool.name() == crate::tool_names::SCHEDULE_REQUEST)
        {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::server_text(
                    crate::schedule::proposal::clock_prompt(session, current_unix_ms(deps.clock)?),
                ),
            );
        }
        if deps.model.command_completion_event_id().is_some() {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::constant(
                    crate::command_completion::INTERPRETATION_INSTRUCTION,
                ),
            );
            if state.completion_protocol_retries > 0 {
                crate::runtime_context::append(
                    &mut system_prompt,
                    &crate::model_content::ModelContent::constant(
                        "\nYour previous response was discarded for emitting a tool invocation. Return only a natural-language interpretation; no additional operation has been executed.",
                    ),
                );
            }
        }
        if session.agent_role.workbench_id().is_some() {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::constant(
                    "\n\nWORKBENCH COORDINATION: Use the available reads to understand the work and its selected targets. Delegate work that changes a device or writes to an external system. Use the original request and report references for follow-up.",
                ),
            );
        }
        if let Some(tag) = session
            .response_locale
            .as_deref()
            .and_then(crate::runtime_context::locale_tag)
        {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::builder()
                    .text("\n\nWrite natural-language answers and progress explanations in BCP-47 locale ")
                    .server(&tag)
                    .text(". Tool names, commands, and JSON fields remain unchanged.")
                    .build(),
            );
        }
        let mut disclosure_projection = None;
        if disclosure_enabled {
            let providers = deps.provider_registry.ok_or_else(|| AgentError {
                kind: AgentErrorKind::Internal,
                message: "AI Agent capability disclosure has no Provider registry".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })?;
            let inventory = step_inventory.as_deref().ok_or_else(|| AgentError {
                kind: AgentErrorKind::Internal,
                message: "AI Agent capability disclosure has no live inventory".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })?;
            let advertised = exposed.iter().map(|tool| tool.name()).collect();
            let mut projection = crate::capability_disclosure::project_advertised(
                providers,
                inventory,
                &raw_provider_exposed,
                permission_candidates,
                deferred_builtin_tools,
                &session.capability_disclosure,
                &advertised,
                pinned_context.max_context_tokens,
                search,
            )
            .map_err(|error| AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: format!("capability disclosure projection failed: {error:?}"),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            })?;
            let mut index = std::mem::take(&mut projection.index_prompt);
            if allow_device_reads && !adjustment {
                index.push_str(&crate::request_devices::prerequisite_hints(
                    &request_devices,
                    session,
                    providers,
                    deps.model.supports_image_input(),
                    deps.tools.original_read_context(),
                    &advertised,
                    crate::capability_disclosure::MAX_CAPABILITY_INDEX_BYTES
                        .saturating_sub(index.len()),
                ));
            }
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::server_text(format!("\n\n{index}")),
            );
            if !projection.detail_prompt.is_empty() {
                crate::runtime_context::append(
                    &mut system_prompt,
                    &crate::model_content::ModelContent::server_text(format!(
                        "\n\n{}",
                        projection.detail_prompt
                    )),
                );
            }
            projection.index_utf8_bytes = index.len();
            projection.index_prompt = index;
            disclosure_projection = Some(projection);
        }
        if !request_devices.is_empty() {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::request_devices::catalogue(
                    session,
                    &request_devices,
                    &selected_reads,
                    deps.tools.original_read_context(),
                    can_request_selected_command,
                    &shown_directories,
                ),
            );
        } else if exposed
            .iter()
            .any(|tool| tool.name() == crate::command_confirmation::COMMAND_TOOL)
        {
            crate::runtime_context::append(
                &mut system_prompt,
                &crate::model_content::ModelContent::server_text(
                    "\n\nA sandboxed command can also write a few platform implicit locations (the user temp directory on macOS, /dev/shm on Linux, TEMP/TMP, low-integrity locations and other prepared sandbox roots of the same user on Windows); the approval card lists them.",
                ),
            );
        }
        // Project fixed business guidance and retain the verified evidence labels.
        for event in std::mem::take(&mut system_prompt.denial_notices) {
            let notice =
                crate::approval_review::ai_review_denial_notice(&event, session).map_err(|_| {
                    AgentError {
                        kind: AgentErrorKind::Internal,
                        message: "AI approval denial receipt is invalid".into(),
                        retryable: false,
                        safe_for_model: false,
                        error_code: None,
                    }
                })?;
            if let Some(notice) = notice {
                crate::runtime_context::append(&mut system_prompt, &notice.content);
            }
        }
        crate::future::boxed(|| deliver_pending_results(deps, session)).await?;
        let mut skill_messages = Vec::new();
        if session.surface == AgentSessionSurface::AiAgent
            && deps.model.command_completion_event_id().is_none()
            && let Some(policy) = deps.model.model_egress_policy()?
        {
            let owner_proof = (!session
                .agent_data
                .as_ref()
                .is_some_and(|scope| scope.temporary))
            .then(|| u64::try_from(session.policy_revision).ok())
            .flatten()
            .map(|rev| (session.actor_id.as_str(), rev));
            let available = |name: &str| {
                exposed
                    .iter()
                    .copied()
                    .chain(deferred_builtin_tools)
                    .any(|tool| tool.name() == name)
            };
            let recommendations = crate::skills::Recommendations {
                history_bundled: crate::skills::history::bundled_names_in_history(
                    session,
                    &skill_catalog,
                ),
                proposals: available(crate::tool_names::SKILL_PROPOSE)
                    || available(crate::tool_names::SKILL_PROPOSE_REMOVAL),
                issue_read: available(crate::tool_names::ISSUE_READ),
                issue_reply: available(crate::tool_names::ISSUE_PREPARE_REPLY),
                web_devices: request_devices
                    .iter()
                    .filter(|device| {
                        allow_device_reads
                            && !adjustment
                            && device.online
                            && device.read_target.is_some()
                            && crate::skills::Recommendations::browser_ready(
                                &device.ready_provider_ids,
                            )
                    })
                    .filter_map(|device| {
                        session
                            .ui_references
                            .device_alias(&device.target_ref)
                            .map(str::to_owned)
                    })
                    .collect(),
            };
            let (state, prepared) = crate::skills::history::prepare(
                session,
                &skill_catalog,
                owner_proof,
                &policy.destination,
            )?;
            skill_messages = state.project_with_runtime(
                session.input_revision,
                owner_proof,
                &policy.destination,
                &skill_catalog,
                &recommendations,
                &mut system_prompt,
            )?;
            if !prepared.is_empty() {
                skill_messages[0].prepared_skills = Some(std::sync::Arc::new(prepared));
            }
        }
        if split_runtime && system_prompt.data_envelope.is_none() {
            let parent = crate::permission_resume::latest_user_requirement(&session.conversation)
                .and_then(|message| message.data_envelope.as_ref());
            let destination = deps
                .model
                .model_egress_policy()?
                .map(|policy| policy.destination);
            crate::runtime_context::label(&mut system_prompt, parent, destination.as_ref())?;
        }
        let home_projection = match (
            deps.interactive_user_home,
            deps.interactive_user_home_incarnation,
        ) {
            (Some(home), Some(incarnation)) => interactive_user_home_projection(
                Some(home),
                Some(incarnation),
                system_prompt.data_envelope.as_ref(),
                turn_id,
                current_unix_ms(deps.clock)?,
            )?,
            _ => None,
        };
        let mut messages = vec![*system_prompt];
        if adjustment {
            messages.push(ChatMessage::public_system(format!("owner-adjustment-{turn_id}"), "The owner closed the question card. Ask one brief question in the current conversation about what they want adjusted. Use their language and ordinary text. Wait for their reply."));
        } else if crate::owner_question::planning_reply(session) {
            messages.push(ChatMessage::public_system(
                format!("owner-goal-adjustment-{turn_id}"),
                "The owner has replied to your adjustment question. If their reply changes the goal itself, propose the complete revised goal with goal_request. If it only clarifies how to proceed, acknowledge it briefly in ordinary text and the existing goal will resume.",
            ));
        }
        messages.extend(skill_messages);
        if session.surface == AgentSessionSurface::AiAgent
            && let Some(data) = &session.agent_data
            && !data.instructions.content.is_empty()
        {
            let destination = deps
                .model
                .model_egress_policy()?
                .ok_or_else(|| AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "Personalization requires an authorized model destination".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                })?
                .destination;
            if let Some(projection) = crate::ai_agent::settings::instructions_projection(
                &data.instructions,
                &session.conversation_id,
                destination,
            )? {
                messages.push(projection);
            }
        }
        if let Some(projection) = home_projection {
            messages.push(projection);
        }
        if session.surface == AgentSessionSurface::AiAgent
            && deps.model.command_completion_event_id().is_none()
        {
            // Put the server-owned input watermark at the recency edge of the
            // request. Some OpenAI-compatible models underweight a system prompt
            // when several durable user follow-ups are batched; this marker makes
            // the latest-input rule explicit without copying any user content.
            let marker_id = format!(
                "runtime-input-watermark-{turn_id}-{}",
                session.input_revision
            );
            let mut marker_text = if session.agent_role.subagent().is_some() {
                format!(
                    "RUNTIME SUBAGENT WATERMARK (server authoritative): latest_input_seq={}. Your input is the main agent's tasks and messages, newest last; a permission bridge does not replace them. Keep working through your unfinished tasks and record their states with subagent_report. Request your own permissions when necessary.",
                    session.latest_input_seq
                )
            } else if matches!(
                session.trigger_origin,
                TriggerOrigin::ScheduledTask | TriggerOrigin::ScheduledContinuation
            ) {
                format!(
                    "RUNTIME INPUT WATERMARK (server authoritative): scheduled occurrence={} input_revision={} latest_input_seq={}. Follow the original occurrence and its frozen task instructions. Owner context supplied during a pause is additional data; it does not replace the task, approve an action, expand authority or reset any budget or deadline. Its native time observation identifies the accepted statement time of that specific supplement. The original source input anchor below does not apply to later supplements.",
                    session.current_request_id.as_deref().unwrap_or(""),
                    session.input_revision,
                    session.latest_input_seq
                )
            } else {
                format!(
                    "RUNTIME INPUT WATERMARK (server authoritative): input_revision={} latest_input_seq={}. The newest user message overrides conflicts. Stop superseded work. Continue the task or answer; repeat plan_update only for material progress.",
                    session.input_revision, session.latest_input_seq
                )
            };
            if let Some(data) = &session.agent_data
                && data.current_actor_input_seq > 0
            {
                let anchor = jiff::Timestamp::from_millisecond(
                    data.current_input_recorded_at_unix_ms as i64,
                )
                .map_err(|_| AgentError {
                    kind: AgentErrorKind::Internal,
                    message: "Invalid user statement time anchor".into(),
                    retryable: false,
                    safe_for_model: false,
                    error_code: None,
                })?;
                let timezone = crate::schedule::timezone::zone(&data.current_input_timezone)
                    .map_err(|_| AgentError {
                        kind: AgentErrorKind::Internal,
                        message: "Invalid user statement timezone".into(),
                        retryable: false,
                        safe_for_model: false,
                        error_code: None,
                    })?;
                marker_text.push_str(&format!(" Original user input recorded_at_unix_ms={} statement_timezone={} local_anchor={}. Use this anchor for relative dates in that input, not as evidence of an external action time.",
                    data.current_input_recorded_at_unix_ms, data.current_input_timezone, desk_utils::datetime::rfc3339_at(anchor, timezone.to_offset(anchor))));
            } else if let Some(data) = &session.agent_data {
                // Only a timezone the server recognizes is repeated, so the
                // marker stays server text.
                let timezone = crate::ai_agent::recognized_timezone(&data.current_input_timezone);
                marker_text.push_str(&format!(" The original task has no accepted owner-input timestamp. Its frozen statement_timezone is {timezone}. Do not invent an original owner input date; native supplement anchors and external action times remain distinct."));
            }
            let latest_user =
                crate::permission_resume::latest_user_requirement(&session.conversation).cloned();
            let parent = latest_user
                .as_ref()
                .and_then(|message| message.data_envelope.as_ref());
            messages.push(runtime_notice(
                &marker_id,
                &crate::model_content::ModelContent::server_text(marker_text),
                parent,
                crate::model_message_labels::ServerResultSource::InputWatermark,
            )?);
            if let Some(artifact_projection) = requested_artifact_registry_projection(
                &session.model_conversation(),
                &format!(
                    "runtime-requested-artifacts-{turn_id}-{}",
                    session.input_revision
                ),
                current_unix_ms(deps.clock)?,
            )? {
                messages.push(artifact_projection);
            }
            if session.observe_references()? {
                deps.session_seam.save(session).await?;
            }
            if let Some(result_projection) = reusable_provider_result_projection(
                &session.model_conversation(),
                &format!(
                    "runtime-reusable-results-{turn_id}-{}",
                    session.input_revision
                ),
                current_unix_ms(deps.clock)?,
                Some(&session.ui_references),
            )? {
                messages.push(result_projection);
            }
            let consecutive_user_inputs = session
                .conversation
                .iter()
                .rposition(crate::permission_resume::is_anchor_candidate)
                .map(|position| {
                    session.conversation[..=position]
                        .iter()
                        .rev()
                        .filter(|message| {
                            !crate::permission_resume::is_resume_control_message(message)
                        })
                        .take_while(|message| {
                            crate::permission_resume::is_anchor_candidate(message)
                        })
                        .count()
                })
                .unwrap_or_default();
            // A steering round already places all of its individual corrections
            // at the end of the transcript in acceptance order.
            if consecutive_user_inputs > 1
                && session.steering.is_none()
                && let Some(latest_user) = latest_user
                && crate::permission_resume::is_anchor_candidate(&latest_user)
                && latest_user.safety_review_status
                    != Some(crate::chat::MessageSafetyReviewStatus::Pending)
            {
                // Repeat the exact latest bytes at the recency edge only for a
                // batched follow-up. The repeated bytes need their own derived
                // DataEnvelope: a sink projection intentionally rejects duplicate
                // envelope ids, even when the bytes are identical. Inheriting the
                // parent's sensitivity/destination while recording lineage keeps
                // that fail-closed invariant intact. Older messages remain in
                // context for additive requirements, but cannot outweigh recency.
                let projection_id =
                    format!("runtime-latest-input-{turn_id}-{}", session.input_revision);
                messages.push(latest_user.repeat_as(
                    projection_id,
                    crate::model_message_labels::ServerResultSource::LatestInputProjection,
                )?);
            }
        }
        if state.empty_end_turn_retries > 0 {
            // Some reasoning-capable OpenAI-compatible providers can end a
            // response after emitting only opaque reasoning, especially after
            // a denied tool call. Retry once with a server-owned recency marker
            // instead of persisting an empty agent message. The marker does
            // not grant authority or request a tool; it only asks the model to
            // produce a protocol-visible answer or call on the next response.
            let marker_id = format!(
                "runtime-empty-end-turn-retry-{turn_id}-{}",
                state.empty_end_turn_retries
            );
            let marker_text = "RUNTIME RECOVERY NOTICE (server authoritative): the previous provider response contained reasoning but no agent text or tool call. Continue the same requirement now with either a visible answer or a valid exposed tool call. This notice grants no permission.";
            let parent = crate::permission_resume::latest_user_requirement(&session.conversation)
                .and_then(|message| message.data_envelope.as_ref());
            messages.push(runtime_notice(
                &marker_id,
                &crate::model_content::ModelContent::constant(marker_text),
                parent,
                crate::model_message_labels::ServerResultSource::EmptyEndTurnRetry,
            )?);
        }
        if state.truncated_turn_retries > 0 {
            // A MaxTokens response can contain partial text or an incomplete
            // tool call. Nothing from that response is persisted or
            // dispatched. Give the provider one bounded chance to continue
            // with a concise, protocol-visible result while preserving the
            // same durable requirement and already-authorized grants.
            let marker_id = format!(
                "runtime-truncated-turn-retry-{turn_id}-{}",
                state.truncated_turn_retries
            );
            let marker_text = "RUNTIME RECOVERY NOTICE (server authoritative): the previous provider response reached its output-token limit and was discarded before any agent text or tool call was committed. Continue the same requirement now. Do not repeat prior reasoning. Produce only the minimum valid exposed tool call(s) needed for the next step, or a concise visible answer if no tool is needed. Re-read current authorized grants and preserve approved exact inputs. This notice grants no permission.";
            let parent = crate::permission_resume::latest_user_requirement(&session.conversation)
                .and_then(|message| message.data_envelope.as_ref());
            messages.push(runtime_notice(
                &marker_id,
                &crate::model_content::ModelContent::constant(marker_text),
                parent,
                crate::model_message_labels::ServerResultSource::TruncatedTurnRetry,
            )?);
        }
        if state.invalid_tool_argument_retries > 0 {
            // The rejected response was discarded before anything was recorded or
            // dispatched. The notice carries no model output and grants nothing.
            let marker_id = format!(
                "runtime-invalid-tool-arguments-retry-{turn_id}-{}",
                state.invalid_tool_argument_retries
            );
            let marker_text = "RUNTIME RECOVERY NOTICE (server authoritative): the previous response had tool call arguments that were not valid JSON and was discarded before it was recorded or executed. Continue the task and send complete, valid JSON arguments. This notice grants no authority.";
            let parent = crate::permission_resume::latest_user_requirement(&session.conversation)
                .and_then(|message| message.data_envelope.as_ref());
            messages.push(runtime_notice(
                &marker_id,
                &crate::model_content::ModelContent::constant(marker_text),
                parent,
                crate::model_message_labels::ServerResultSource::InvalidToolArgumentsRetry,
            )?);
        }
        // Reserve the concrete per-step prompt and API tool bytes before the
        // history window is selected. All transient blocks are included; only
        // protocol framing uses the reserve. Final wire encoding is rechecked.
        const REQUEST_FRAMING_RESERVE_BYTES: usize = 0;
        let display_capable = session.surface == AgentSessionSurface::AiAgent
            && crate::openui::supports_display(session)
            && deps.model.command_completion_event_id().is_none();
        let mixed = display_capable
            && session
                .skills
                .openui_enabled(session.input_revision, &skill_catalog);
        session.ui_references.openui = mixed;
        let sample_changed = mixed
            && crate::openui::register_samples(&mut session.ui_references, &session.conversation)?;
        let history_changed = session.observe_references()?;
        let runtime_changed = session.ui_references.observe(&messages)?;
        let sources = session
            .conversation
            .iter()
            .map(|message| message.message_id.clone())
            .collect();
        let protected = session.protected_references();
        let pruned = session.ui_references.retain_sources(&sources, &protected);
        if devices_changed || history_changed || sample_changed || runtime_changed || pruned {
            deps.session_seam.save(session).await?;
        }
        // One platform-rule and owner-secret snapshot for the overhead
        // estimate, the per-message costs and the request sent below.
        let custom_redaction = crate::redaction::custom::installed();
        let known_secrets = deps.known_secrets.clone();
        let runtime: RuntimePhase<'a> = crate::future::phase(|| async move {
            let mut overhead_request = Box::new(ModelRequest::text_only(
                messages
                    .iter()
                    .cloned()
                    .chain(split_runtime.then(|| (*stable_system).clone()))
                    .collect(),
                deps.response_format.clone(),
            ));
            overhead_request.tools = specs.clone();
            overhead_request.custom_redaction = custom_redaction.clone();
            overhead_request.known_secrets = known_secrets.clone();
            overhead_request.ui_references = Some(session.ui_references.clone());
            let result_locators = crate::result_model_ids::locators(&session.model_conversation());
            overhead_request.result_locators = result_locators.clone();
            let overhead_request = crate::ui_model_ids::project_request(&overhead_request);
            let tool_spec_bytes =
                crate::token_estimate::estimate_serialized_tokens(&overhead_request.tools)
                    .ok_or_else(|| {
                        model_context_error(
                            crate::model_context::ModelContextError::ContextCostOverflow,
                        )
                    })?;
            let mut system_prompt_bytes = Some(0usize);
            // Skill projections are reported separately from the system
            // prompt and other overhead; the parts still sum to the same total.
            let (mut skill_system_bytes, mut skill_other_bytes) = (0usize, 0usize);
            let message_overhead_bytes = overhead_request
                .messages
                .iter()
                .try_fold(0usize, |total, message| {
                    let cost = crate::trim::model_context_cost(message);
                    let skill = crate::skills::is_projection(message);
                    if message.role == ChatRole::System {
                        if skill {
                            skill_system_bytes = skill_system_bytes.saturating_add(cost);
                        } else {
                            system_prompt_bytes =
                                system_prompt_bytes.and_then(|bytes| bytes.checked_add(cost));
                        }
                    } else if skill {
                        skill_other_bytes = skill_other_bytes.saturating_add(cost);
                    }
                    total.checked_add(cost)
                })
                .ok_or_else(|| {
                    model_context_error(
                        crate::model_context::ModelContextError::ContextCostOverflow,
                    )
                })?;
            // Allow for projected metadata before trimming. The actual wire request is measured below.
            let sample_tokens = if mixed {
                crate::openui::sample_reserve(&session.conversation)
            } else {
                0
            };
            let request_overhead_tokens = message_overhead_bytes
                .checked_add(sample_tokens)
                .and_then(|n| n.checked_add(tool_spec_bytes))
                .and_then(|value| value.checked_add(REQUEST_FRAMING_RESERVE_BYTES))
                .ok_or_else(|| {
                    model_context_error(
                        crate::model_context::ModelContextError::ContextCostOverflow,
                    )
                })?;
            let mut history_policy = pinned_context
                .clone()
                .with_request_overhead_tokens(request_overhead_tokens)
                .map_err(model_context_error)?;
            let request_budget = system_prompt_bytes.and_then(|system_prompt_tokens| {
                Some(crate::context_usage::ContextRequestBudget {
                    system_prompt_tokens,
                    tool_definitions_tokens: tool_spec_bytes,
                    other_overhead_tokens: message_overhead_bytes
                        .checked_sub(system_prompt_tokens)?
                        .checked_sub(skill_system_bytes)?
                        .checked_sub(skill_other_bytes)?
                        .checked_add(sample_tokens)?
                        .checked_add(REQUEST_FRAMING_RESERVE_BYTES)?,
                    skill_tokens: skill_system_bytes + skill_other_bytes,
                })
            });
            let mut source_or_profile_changed = false;
            if let Some(observation) = &mut session.latest_model_context {
                let changed = observation.source_context_key.as_ref()
                    != Some(&pinned_context.source_context_key)
                    || observation.profile_revision != pinned_context.profile_revision;
                observation.stale |= changed;
                source_or_profile_changed = changed;
            }
            if source_or_profile_changed && let Some(basis) = &mut session.context_usage_basis {
                basis.reset_calibration();
            }
            if session.observe_references()? {
                deps.session_seam.save(session).await?;
            }
            let display = crate::goal_projection::display_summary_ids(&session.conversation);
            let cost_start = {
                let policy_key = pinned_context.key();
                session
                    .model_context_state
                    .entries
                    .iter()
                    .find(|entry| entry.policy_key == policy_key)
                    .and_then(|entry| entry.checkpoint.as_ref())
                    .and_then(|cp| {
                        let through = cp.v1().covered_through_message_id.as_str();
                        let mut pos = session
                            .conversation
                            .iter()
                            .position(|m| m.message_id == through)?;
                        while pos > 0
                            && matches!(
                                session.conversation[pos].role,
                                ChatRole::Tool | ChatRole::UntrustedOutput
                            )
                        {
                            pos -= 1;
                        }
                        let prefix_ready = session.conversation[..pos].iter().all(|m| {
                            display.contains(&m.message_id) || m.prepared_context_cost.0.is_some()
                        });
                        prefix_ready.then_some(pos)
                    })
                    .unwrap_or(0)
            };
            {
                let locator_index = crate::result_model_ids::LocatorIndex::new(&result_locators);
                let guidance = messages
                    .iter()
                    .find_map(|msg| msg.prepared_skills.as_deref());
                for source in &mut session.conversation[cost_start..] {
                    if display.contains(&source.message_id) {
                        source.prepared_context_cost.0 = Some(crate::trim::PreparedMessageCost {
                            tokens: 0,
                            replay_tokens: 0,
                        });
                        continue;
                    }
                    let mut projected = source.clone();
                    projected.prepared_context_cost.0 = None;
                    crate::ui_model_ids::project_model_message_indexed(
                        &mut projected,
                        Some(&session.ui_references),
                        &result_locators,
                        &locator_index,
                        crate::model_profile::ModelUseCase::Agent,
                    );
                    projected.redact_credentials(&custom_redaction, &known_secrets);
                    if crate::ui_model_tree::format(&mut projected, Some(&session.ui_references)) {
                        crate::ui_model_ids::project_call_facts(&mut projected);
                        session.ui_references.label_evidence(&mut projected);
                    }
                    crate::thinking_context::project_replay(
                        &mut projected,
                        pinned_context.reasoning_contract,
                    );
                    crate::thinking_context::project_response_replay(
                        &mut projected,
                        pinned_context.reasoning_contract,
                        Some(&pinned_context.source_context_key),
                        search,
                    );
                    if pinned_context.anthropic_prefix_binding {
                        crate::thinking_context::project_known_invalid(
                            &mut projected,
                            &session.thinking_prefix,
                        );
                    }
                    source.prepared_context_cost.0 = Some(crate::trim::PreparedMessageCost {
                        tokens: crate::trim::model_context_cost(&projected)
                            .saturating_add(crate::skills::history::cost(source, guidance)),
                        replay_tokens: crate::trim::model_replay_cost(&projected),
                    });
                }
            }
            crate::conversation_attachment::model_read::validate_pending_reads(
                deps.session_seam,
                session,
            )
            .await?;
            let runtime_messages = messages;
            let mut messages = Vec::with_capacity(runtime_messages.len() + 1);
            if split_runtime {
                messages.push(*stable_system);
                // Skills and personalization lead the conversation history
                // (`assemble_context_request` skips them), so owner guidance is
                // never read as the newest input at the request tail.
                let (leading, rest): (Vec<_>, Vec<_>) =
                    runtime_messages.into_iter().partition(|message| {
                        crate::skills::is_projection(message)
                            || crate::ai_agent::settings::is_personalization_projection(message)
                    });
                messages.extend(leading);
                messages.extend(rest);
            } else {
                messages.extend(runtime_messages);
            }
            if session.agent_role.issue_source().is_some()
                && deps.model.command_completion_event_id().is_none()
            {
                messages
                    .extend(crate::future::boxed(|| deps.model.issue_supplements(session)).await?);
            }
            let goal_destination = deps
                .model
                .model_egress_policy()?
                .map(|policy| policy.destination);
            if !adjustment && session.trigger_origin == TriggerOrigin::GoalContinuation {
                let goal = deps.session_seam.load_claimed_goal(session).await?;
                // Goal markers show these message ids; they are rebuilt every step.
                session.ui_references.register_message_ids(
                    [
                        goal.original_source_message_id.as_str(),
                        goal.source_message_id.as_str(),
                    ]
                    .into_iter()
                    .chain(
                        goal.checkpoint.iter().flat_map(|checkpoint| {
                            checkpoint.evidence_ids.iter().map(String::as_str)
                        }),
                    ),
                )?;
                if goal.goal_revision > 1 {
                    let original_source = session
                        .conversation
                        .iter()
                        .find(|message| message.message_id == goal.original_source_message_id)
                        .and_then(|message| message.data_envelope.as_ref())
                        .ok_or_else(|| {
                            crate::goal_tools::invalid(
                                "original goal evidence is unavailable for this model request",
                            )
                        })?;
                    messages.push(crate::goal_projection::original_message(
                        &goal,
                        original_source,
                        goal_destination.as_ref(),
                    )?);
                }
                let source = session
                    .conversation
                    .iter()
                    .find(|message| message.message_id == goal.source_message_id)
                    .and_then(|message| message.data_envelope.as_ref())
                    .ok_or_else(|| AgentError {
                        kind: AgentErrorKind::PermissionDenied,
                        message: "goal source evidence is unavailable for this model request"
                            .into(),
                        retryable: false,
                        safe_for_model: true,
                        error_code: None,
                    })?;
                messages.push(crate::goal_projection::state_message(
                    &goal,
                    source,
                    goal_destination.as_ref(),
                )?);
            } else if let Some(goal) = planning_goal.as_deref() {
                let source = session
                    .conversation
                    .iter()
                    .find(|message| message.message_id == goal.source_message_id)
                    .and_then(|message| message.data_envelope.as_ref())
                    .ok_or_else(|| {
                        crate::goal_tools::invalid(
                            "goal source evidence is unavailable for clarification",
                        )
                    })?;
                messages.push(crate::goal_projection::clarification_message(
                    goal,
                    source,
                    goal_destination.as_ref(),
                    goal.can_propose_revision(session.input_revision).is_ok(),
                )?);
            }
            if session.trigger_origin == TriggerOrigin::ScheduledContinuation
                && session.scheduled_request.is_some()
            {
                let run =
                    crate::future::boxed(|| deps.session_seam.load_scheduled_run(session)).await?;
                let parent =
                    crate::permission_resume::latest_user_requirement(&session.conversation)
                        .and_then(|message| message.data_envelope.as_ref());
                messages.push(run.message(parent)?);
            }
            if let Some(goal) = latest_completed_goal.as_deref() {
                let marker_id = format!(
                    "goal-completed-hint-{}-{}",
                    goal.goal_id, session.input_revision
                );
                let marker_text = serde_json::json!({
                "authority": "server_completed_goal_hint",
                "goal_id": goal.goal_id,
                "completion_event_seq": goal.checkpoint.as_ref().map(|checkpoint| checkpoint.event_seq),
                "instruction": "If the owner's current request says this completed goal is unfinished, use this goal_id as previous_completed_goal_id in goal_request. Propose the full remaining goal text. This hint does not reopen the goal or grant device authority. The prior result body is only available through the separately authorized conversation history."
            }).to_string();
                let parent =
                    crate::permission_resume::latest_user_requirement(&session.conversation)
                        .and_then(|message| message.data_envelope.as_ref());
                messages.push(runtime_notice(
                    &marker_id,
                    &crate::model_content::ModelContent::server_text(marker_text),
                    parent,
                    crate::model_message_labels::ServerResultSource::GoalCompletedHint,
                )?);
            }
            if state.goal_correction_attempted {
                let marker_id = format!("goal-control-correction-{turn_id}");
                let marker_text = "The preceding answer did not end this goal segment. Call goal_control now with a factual continue, wait, complete, or blocked decision using exactly decision and message. Do not call a device tool in this response.";
                let parent =
                    crate::permission_resume::latest_user_requirement(&session.conversation)
                        .and_then(|message| message.data_envelope.as_ref());
                messages.push(runtime_notice(
                    &marker_id,
                    &crate::model_content::ModelContent::constant(marker_text),
                    parent,
                    crate::model_message_labels::ServerResultSource::GoalControlCorrection,
                )?);
            }
            // The ids the model is about to see. A pending auto-trigger whose completion
            // message is in this request is cleared once the model reacts to it (the
            // agent answer / tool-call save below), so it never fires an automation
            // turn for a result the model already handled.
            let observation = deps
                .model
                .observation_context(
                    crate::model_profile::ModelUseCase::Agent,
                    crate::model_observability::Origin::from(session.trigger_origin),
                )
                .map(|mut context| {
                    if deps.model.command_completion_event_id().is_none() {
                        context.bind_session(&session.conversation_id, &session.created_at);
                    }
                    context
                });
            let request = Box::new(ModelRequest {
                timing: crate::request_timing::RequestTiming::start(
                    observation.as_ref().map(|context| context.call_id.as_str()),
                ),
                observation,
                messages,
                native_tools: native.then(|| {
                    crate::native_tools::NativeTools::seed(search, &specs, session, &pinned_context)
                }),
                tools: specs,
                tool_requirements,
                tool_choice: if require_tool_choice && !state.required_tool_choice_rejected {
                    crate::chat::ToolChoice::Required
                } else {
                    crate::chat::ToolChoice::Auto
                },
                response_format: if session.agent_role.subagent().is_some() {
                    crate::prompt::ResponseFormatSpec::None
                } else {
                    deps.response_format.clone()
                },
                use_case: crate::model_profile::ModelUseCase::Agent,
                thinking_prefix: Some(session.thinking_prefix.clone()),
                protected_replay_message_ids: crate::thinking_context::protected_replay_ids(
                    session,
                ),
                context_conversation_id: Some(session.conversation_id.clone()),
                pinned_source_context_key: Some(pinned_context.source_context_key.clone()),
                ui_references: Some(session.ui_references.clone()),
                result_locators,
                previous_cache_projection: if deps.model.command_completion_event_id().is_none() {
                    session.cache_projection.clone()
                } else {
                    None
                },
                delegation_call: None,
                preparation: None,
                agent_data: None,
                compression_identity: None,
                issue_reply: None,
                caller_output_hard_cap: None,
                custom_redaction,
                known_secrets,
                recovery_tools: None,
                issued_call_ids: session.issued_call_ids(),
                authorization_history: None,
                speculative_input_permit: active_pending_input_permit(session),
            });
            let mut _observation_preflight =
                crate::model_observability::PreflightObservation::new(request.observation.clone());
            let mut request = if let Some(event_id) = deps.model.command_completion_event_id() {
                project_command_completion(deps, session, event_id, request).await?
            } else {
                request
            };
            let context: ContextPhase<'a> = crate::future::phase(|| async move {
                let permission_candidates = owned_permission_candidates.as_slice();
                let base_preparation = request
                    .timing
                    .measure("base", || deps.model.prepare_request(&request))?;
                request.timing.step("attachments");
                let unavailable_attachment_ids = if session.owner_uploads.is_empty() {
                    std::collections::BTreeSet::new()
                } else {
                    let ids: Vec<String> = session
                        .owner_uploads
                        .iter()
                        .map(|upload| upload.attachment_id.clone())
                        .collect();
                    crate::future::boxed(|| {
                        deps.session_seam.unavailable_attachment_ids(session, &ids)
                    })
                    .await?
                };
                request.timing.step("context");
                let (context_view, prepared_assembled, prepared_baseline) =
                    match crate::future::boxed(|| {
                        prepare_model_context(
                            deps,
                            session,
                            turn_id,
                            &mut history_policy,
                            &mut state.compression_attempted,
                            &mut state.pressure_release_step,
                            if goal_control_only || adjustment {
                                None
                            } else if deps
                                .max_steps_per_turn
                                .saturating_sub(session.current_turn_steps)
                                < 2
                                || crate::focus_epoch::MAX_FOCUS_EPOCH_STEPS
                                    .saturating_sub(session.focus_epoch.steps_used)
                                    < 2
                            {
                                Some(0)
                            } else {
                                Some(state.repeats.remaining(
                                    crate::tool_names::CONVERSATION_LOAD_HISTORY,
                                    deps.max_same_tool_per_turn,
                                ))
                            },
                            &request,
                            base_preparation.as_ref(),
                            &unavailable_attachment_ids,
                            sink,
                        )
                    })
                    .await
                    {
                        Ok(PrepareContextResult::Ready(prepared)) => {
                            state.last_policy_key = Some(prepared.view.policy_key.clone());
                            (prepared.view, prepared.assembled, prepared.preparation)
                        }
                        Ok(PrepareContextResult::Retry) => {
                            _observation_preflight.bind(None);
                            return Ok(PhaseResult::Complete(None));
                        }
                        Ok(PrepareContextResult::Aborted(abort)) => {
                            _observation_preflight.bind(None);
                            return Ok(PhaseResult::Complete(Some(
                                finish_speculative_input_abort(session, abort, sink),
                            )));
                        }
                        Err(error) => return Err(error),
                    };
                request.timing.step("project");
                // Both checkpoints and inline historical receipts require recall.
                let adopted_checkpoint = context_view
                    .messages
                    .iter()
                    .any(|message| message.role == ChatRole::ContextSummary);
                let actual_tool_spec_bytes = sync_history_tool(
                    &mut request,
                    &mut owned_exposed,
                    deps.registry,
                    adopted_checkpoint || context_view.tools.needs_history(),
                    !goal_control_only && !adjustment,
                    tool_spec_bytes,
                )?;
                // Compression may have registered aliases for a new checkpoint.
                let active_cp = adopted_checkpoint
                    .then(|| {
                        session
                            .model_context_state
                            .checkpoint_for_key(&context_view.policy_key)
                            .cloned()
                    })
                    .flatten();
                let mut alias_changed = crate::work_state::observe_pending_event_aliases(
                    &mut session.ui_references,
                    &session.pending_model_events,
                    &session.pending_auto_triggers,
                )?;
                if active_cp.is_some() {
                    let anchor_sel = select_context_request_anchors(
                        &request,
                        &context_view,
                        session,
                        history_policy.history_context_tokens(),
                    )?;
                    alias_changed |= crate::work_state::observe_handoff_aliases(
                        &mut session.ui_references,
                        active_cp.as_ref(),
                        &anchor_sel.omitted_ids,
                    )?;
                }
                if alias_changed {
                    let _save = request.timing.scope("save");
                    deps.session_seam.save(session).await?;
                }
                let mut removed_latest_input_bytes = 0usize;
                let mut added_work_state_bytes = 0usize;
                let mut work_state_message_id: Option<String> = None;
                let mut shown_pending_event_ids: Vec<String> = Vec::new();
                let mut reused_preparation: Option<
                    crate::model_preparation::ModelRequestPreparation,
                > = None;
                if deps.model.command_completion_event_id().is_none() {
                    let pre_latest_inputs: Vec<ChatMessage> = request
                        .messages
                        .iter()
                        .filter(|message| message.message_id.starts_with("runtime-latest-input-"))
                        .cloned()
                        .collect();
                    let can_reuse_assembled = !alias_changed
                        && active_cp.is_none()
                        && prepared_assembled.as_ref().is_some_and(|assembled| {
                            assembled.request.tools.len() == request.tools.len()
                                && assembled
                                    .request
                                    .tools
                                    .iter()
                                    .zip(&request.tools)
                                    .all(|(a, b)| a.name == b.name)
                        });
                    let assembled =
                        if can_reuse_assembled && let Some(assembled) = prepared_assembled {
                            reused_preparation = prepared_baseline;
                            assembled
                        } else {
                            request.ui_references = Some(session.ui_references.clone());
                            let now_ms = if session.surface == AgentSessionSurface::AiAgent {
                                current_unix_ms(deps.clock)?
                            } else {
                                0
                            };
                            assemble_context_request(
                                &request,
                                &context_view,
                                session,
                                active_cp.as_ref(),
                                &session.ui_references,
                                &unavailable_attachment_ids,
                                now_ms,
                                history_policy.history_context_tokens(),
                            )?
                        };
                    request = assembled.request;
                    work_state_message_id = assembled.work_state_message_id;
                    shown_pending_event_ids = assembled.shown_pending_event_ids;
                    for pre in &pre_latest_inputs {
                        if !request
                            .messages
                            .iter()
                            .any(|message| message.message_id == pre.message_id)
                        {
                            let mut projected = pre.clone();
                            crate::ui_model_ids::project_model_message(
                                &mut projected,
                                request.ui_references.as_ref(),
                                &request.result_locators,
                                crate::model_profile::ModelUseCase::Agent,
                            );
                            removed_latest_input_bytes = removed_latest_input_bytes
                                .saturating_add(crate::trim::model_context_cost(&projected));
                        }
                    }
                    if let Some(ws) = request
                        .messages
                        .iter()
                        .find(|message| message.message_id.starts_with("runtime-work-state-"))
                    {
                        let mut projected = ws.clone();
                        crate::ui_model_ids::project_model_message(
                            &mut projected,
                            request.ui_references.as_ref(),
                            &request.result_locators,
                            crate::model_profile::ModelUseCase::Agent,
                        );
                        added_work_state_bytes = crate::trim::model_context_cost(&projected);
                    }
                } else {
                    request.ui_references = Some(session.ui_references.clone());
                }
                request.timing.step("memory");
                let (current_memory_bytes, mut reused_preparation) = crate::future::boxed(|| {
                    agent_data::current::prepare_with_prepared(
                        deps,
                        session,
                        &mut request,
                        turn_id,
                        reused_preparation,
                    )
                })
                .await?;
                request.timing.step("finalize");
                // Current memory preparation may have reloaded the committed alias
                // table. Keep candidate aliases private until this reply is saved.
                if let Some(refs) = &mut request.ui_references
                    && refs.register_message_ids(context_view.tools.aliases())?
                {
                    reused_preparation = None;
                }
                let historical_skill_tokens = request
                    .messages
                    .iter()
                    .filter(|m| {
                        m.message_id.starts_with("skill-history-")
                            || m.message_id.starts_with("skill-authored-")
                                && m.message_id.contains("-load-")
                    })
                    .map(crate::trim::model_context_cost)
                    .sum::<usize>();
                let mut usage_policy = history_policy.clone();
                usage_policy.ephemeral_input_limit_tokens = None;
                usage_policy.request_overhead_tokens = usage_policy
                    .request_overhead_tokens
                    .saturating_sub(tool_spec_bytes)
                    .saturating_sub(removed_latest_input_bytes)
                    .checked_add(actual_tool_spec_bytes)
                    .and_then(|value| value.checked_add(added_work_state_bytes))
                    .and_then(|value| value.checked_add(current_memory_bytes))
                    .and_then(|value| value.checked_add(historical_skill_tokens))
                    .ok_or_else(|| {
                        model_context_error(
                            crate::model_context::ModelContextError::ContextCostOverflow,
                        )
                    })?;
                let mut request_budget = request_budget;
                if let Some(budget) = request_budget.as_mut() {
                    budget.skill_tokens += historical_skill_tokens;
                    budget.tool_definitions_tokens = actual_tool_spec_bytes;
                    budget.other_overhead_tokens = budget
                        .other_overhead_tokens
                        .saturating_sub(removed_latest_input_bytes)
                        .saturating_add(added_work_state_bytes)
                        .saturating_add(current_memory_bytes);
                }
                let mut delivered_owner_image_ids: Vec<String> = Vec::new();
                if !session.pending_owner_images.is_empty()
                    && deps.model.command_completion_event_id().is_none()
                {
                    let delivery = crate::future::boxed(|| {
                        deliver_pending_owner_images(deps, session, &mut request)
                    })
                    .await?;
                    if !delivery.stale_ids.is_empty() {
                        session.clear_pending_owner_images(&delivery.stale_ids);
                        deps.session_seam.save(session).await?;
                    }
                    if let Some(decision) = delivery.blocked_decision {
                        return Ok(PhaseResult::Complete(Some(LoopOutcome::ContentRejected(
                            decision,
                        ))));
                    }
                    if !delivery.delivered_ids.is_empty() {
                        reused_preparation = None;
                    }
                    delivered_owner_image_ids = delivery.delivered_ids;
                }
                if sample_tokens > 0 {
                    reused_preparation = None;
                }
                let preparation = match reused_preparation {
                    Some(prepared) => Some(prepared),
                    None => request
                        .timing
                        .measure("final", || deps.model.prepare_request(&request))?,
                };
                if let Some(prepared) = &preparation {
                    prepared.require_fit()?;
                }
                let assembled_request_cost = preparation.as_ref().map_or_else(
                    || {
                        request
                            .messages
                            .iter()
                            .map(crate::trim::model_context_cost)
                            .sum::<usize>()
                            .saturating_add(history_policy.request_overhead_tokens)
                    },
                    |prepared| prepared.estimated_input_tokens,
                );
                let request_message_ids: HashSet<String> = preparation.as_ref().map_or_else(
                    || {
                        request
                            .messages
                            .iter()
                            .map(|message| message.message_id.clone())
                            .collect()
                    },
                    |prepared| prepared.source_message_ids.iter().cloned().collect(),
                );
                let recalled_history_ids =
                    collect_recalled_history_ids(&request.messages, &request_message_ids);
                let (projected_for_capture, first_sent_targets, first_sent_visible) =
                    crate::ui_model_ids::collect_first_sent_projection(
                        &request,
                        &request_message_ids,
                        &session.conversation,
                    );
                let accepted_tools =
                    crate::model_context::tool_history::Accepted::capture_with_projected(
                        &session.model_context_state,
                        &history_policy.key(),
                        &request,
                        &request_message_ids,
                        &projected_for_capture,
                    );
                let sent_tool_outputs = crate::ui_model_ids::finish_first_sent_tool_outputs(
                    &projected_for_capture,
                    first_sent_targets,
                    first_sent_visible,
                );
                let sent_tool_outputs =
                    (!sent_tool_outputs.0.is_empty()).then(|| Box::new(sent_tool_outputs));
                let authorized_shown_pending_ids = if work_state_message_id
                    .as_deref()
                    .is_some_and(|id| request_message_ids.contains(id))
                {
                    shown_pending_event_ids
                } else {
                    Vec::new()
                };
                let request_projection = if deps.model.command_completion_event_id().is_none() {
                    let mut handles = session.delivered_handles.clone();
                    handles.merge_from_projected_messages(
                        &projected_for_capture.messages,
                        &session.ui_references,
                    );
                    let session_message_ids: std::collections::HashSet<&str> = session
                        .conversation
                        .iter()
                        .map(|source| source.message_id.as_str())
                        .collect();
                    let projected_history = request
                        .messages
                        .iter()
                        .filter(|message| {
                            request_message_ids.contains(&message.message_id)
                                && (session_message_ids.contains(message.message_id.as_str())
                                    || message.role == ChatRole::ContextSummary)
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut basis =
                        crate::context_usage::ContextUsageBasis::observe_with_archive_offset(
                            &session.conversation,
                            &projected_history,
                            &usage_policy,
                            session.archived_message_count as usize,
                        );
                    if let Some(existing) = &session.context_usage_basis
                        && !source_or_profile_changed
                    {
                        let mut carried = existing.calibration;
                        carried.clear_anchor();
                        basis = basis.with_calibration(carried);
                    }
                    if let Some(prepared) = &preparation {
                        let base = base_preparation.as_ref().unwrap_or(prepared);
                        let tool_tokens = prepared.tool_definitions_tokens;
                        let overhead = usage_policy.request_overhead_tokens;
                        let system_tokens =
                            base.system_prompt_tokens.saturating_sub(skill_system_bytes);
                        let other_tokens = overhead
                            .saturating_sub(base.system_prompt_tokens)
                            .saturating_sub(tool_tokens);
                        let other_without_skills = other_tokens
                            .saturating_sub(skill_other_bytes + historical_skill_tokens);
                        basis = basis
                            .with_wire_projection(prepared)
                            .with_request_budget(Some(
                                crate::context_usage::ContextRequestBudget {
                                    system_prompt_tokens: system_tokens,
                                    tool_definitions_tokens: tool_tokens,
                                    other_overhead_tokens: other_without_skills,
                                    skill_tokens: (base.system_prompt_tokens - system_tokens)
                                        + (other_tokens - other_without_skills),
                                },
                            ));
                    } else {
                        basis = basis.with_request_budget(request_budget);
                    }
                    // Host snapshots pair this projection with the provider observation.
                    Some(Box::new((handles, basis)))
                } else {
                    None
                };
                request.preparation = preparation.map(Box::new);
                if deps.model.collects_projection_metrics() {
                    fn json_len<T: serde::Serialize + ?Sized>(value: &T) -> u64 {
                        struct CountingWriter(usize);
                        impl std::io::Write for CountingWriter {
                            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                                self.0 = self.0.saturating_add(buf.len());
                                Ok(buf.len())
                            }
                            fn flush(&mut self) -> std::io::Result<()> {
                                Ok(())
                            }
                        }
                        let mut writer = CountingWriter(0);
                        serde_json::to_writer(&mut writer, value)
                            .expect("projection metrics value is serializable");
                        u64::try_from(writer.0).unwrap_or(u64::MAX)
                    }
                    let catalog_metrics = deps.capability_catalog_metrics.unwrap_or_default();
                    deps.model.on_model_request_projected(
                        crate::seam::ModelRequestProjectionMetrics {
                            static_instruction_bytes: request
                                .messages
                                .first()
                                .map_or(0, |message| message.text.len() as u64),
                            runtime_context_bytes: request
                                .messages
                                .iter()
                                .position(crate::runtime_context::is_runtime)
                                .map_or(0, |start| json_len(&request.messages[start..])),
                            definition_revision: session.capability_disclosure.definition_revision,
                            message_count: u64::try_from(request.messages.len())
                                .unwrap_or(u64::MAX),
                            message_json_bytes: json_len(&request.messages),
                            advertised_tool_count: u64::try_from(request.tools.len())
                                .unwrap_or(u64::MAX),
                            advertised_tool_json_bytes: json_len(&request.tools),
                            capability_registry_count: catalog_metrics.registry_count,
                            runtime_ready_count: catalog_metrics.runtime_ready_count,
                            permission_candidate_count: u64::try_from(permission_candidates.len())
                                .unwrap_or(u64::MAX),
                            capability_catalog_utf8_bytes: catalog_metrics.catalog_utf8_bytes,
                            capability_index_utf8_bytes: disclosure_projection.as_ref().map_or(
                                0,
                                |projection| {
                                    u64::try_from(projection.index_utf8_bytes).unwrap_or(u64::MAX)
                                },
                            ),
                            loaded_capability_detail_utf8_bytes: disclosure_projection
                                .as_ref()
                                .map_or(0, |projection| {
                                    u64::try_from(projection.detail_utf8_bytes).unwrap_or(u64::MAX)
                                }),
                            loaded_capability_count: u64::try_from(
                                session.capability_disclosure.loaded_tool_names.len(),
                            )
                            .unwrap_or(u64::MAX),
                            authorized_provider_tool_count: u64::try_from(
                                raw_provider_exposed.len(),
                            )
                            .unwrap_or(u64::MAX),
                            conversation_message_count: u64::try_from(
                                session.total_message_count(),
                            )
                            .unwrap_or(u64::MAX),
                            session_snapshot_json_bytes: json_len(session),
                            context_attachment_count: u64::try_from(
                                session.context_attachments.len(),
                            )
                            .unwrap_or(u64::MAX),
                            task_status_item_count: session
                                .task_status_projection
                                .as_ref()
                                .map_or(0, |value| {
                                    u64::try_from(value.items.len()).unwrap_or(u64::MAX)
                                }),
                            permission_request_count: u64::try_from(
                                session.permission_requests.len(),
                            )
                            .unwrap_or(u64::MAX),
                            pending_work_trigger_count: u64::try_from(
                                session.pending_auto_triggers.len(),
                            )
                            .unwrap_or(u64::MAX),
                            unresolved_execution_fact_count: u64::from(!matches!(
                                session.execution_state,
                                ExecutionState::None
                            )),
                        },
                    );
                }

                request.timing.step("revision");
                if let Some(current_input_revision) = deps
                    .session_seam
                    .model_input_revision(session)
                    .await?
                    .filter(|rev| *rev > session.input_revision)
                {
                    return Ok(PhaseResult::Complete(Some(LoopOutcome::Superseded {
                        previous_input_revision: session.input_revision,
                        current_input_revision,
                    })));
                }
                ensure_lease_healthy(deps).await?;
                if disclosure_enabled {
                    let latest = deps.tools.current_grant_disclosure().await?;
                    let now = current_unix_ms(deps.clock)?;
                    let disclosure_changed = match deps.provider_registry {
                        Some(registry) => crate::grant_disclosure::effective_disclosure_changed(
                            authority.as_ref(),
                            latest.as_ref(),
                            session,
                            registry,
                            projection_now,
                            now,
                        ),
                        None => latest != authority,
                    };
                    if disclosure_changed {
                        if state.projection_rebuilds >= 2 {
                            return Err(AgentError { kind: AgentErrorKind::PermissionDenied,
                        message: "Authorization changed repeatedly while preparing model context; retry with current permissions.".into(),
                        retryable: true, safe_for_model: true, error_code: None });
                        }
                        state.projection_rebuilds += 1;
                        return Ok(PhaseResult::Complete(None));
                    }
                }
                state.projection_rebuilds = 0;
                // Interpretation is published only after protocol and safety validation.

                let model: ModelPhase<'a> = crate::future::phase(|| async move {
                    let completion_only = deps.model.command_completion_event_id().is_some();
                    state.physical_model_attempt =
                        state.physical_model_attempt.checked_add(1).ok_or_else(|| {
                            crate::subagent::invalid("physical model attempt counter exhausted")
                        })?;
                    let identity = format!("model:{turn_id}:{}", state.physical_model_attempt);
                    request.timing.step("manifest");
                    crate::future::boxed(|| {
                        agent_data::prepare_request(deps, session, &mut request)
                    })
                    .await?;
                    request.timing.step("budget");
                    let budget = match call_budget::reserve_model(
                        deps,
                        session,
                        &mut request,
                        &identity,
                        crate::subagent::reservation::DelegationCallKind::Model,
                    )
                    .await
                    {
                        Ok(budget) => budget,
                        Err(error) => return Err(error),
                    };
                    request.timing.step("controls");
                    let mut model_controls = crate::model_controls::FrozenModelControls::capture(
                        session,
                        &request
                            .messages
                            .iter()
                            .filter(|message| request_message_ids.contains(&message.message_id))
                            .cloned()
                            .collect::<Vec<_>>(),
                    );
                    let control_export_authorization = deps
                        .model
                        .model_egress_policy()?
                        .map(|policy| policy.export_authorization_id);
                    // Context preparation may have committed a checkpoint in this step.
                    if !completion_only {
                        recoverable.retain(|tool| {
                            session
                                .capability_disclosure
                                .used_tool_names
                                .contains(tool.name())
                                && !request.tools.iter().any(|spec| spec.name == tool.name())
                        });
                        if !recoverable.is_empty() {
                            request.recovery_tools = Some(recoverable.into());
                        }
                    }
                    let recovery_tools = request.recovery_tools.clone();
                    let mut model_tool_definitions = request
                        .tools
                        .iter()
                        .cloned()
                        .map(|mut spec| {
                            crate::ui_model_ids::project_tool(&mut spec);
                            (spec.name.clone(), spec)
                        })
                        .collect::<std::collections::BTreeMap<_, _>>();
                    if let Some(context) = &mut request.observation {
                        context.attribution.contract_revision = format!(
                            "{}.{}",
                            crate::model_observability::DEFINITION_VERSION,
                            session.capability_disclosure.definition_revision
                        );
                    }
                    let tool_view = if disclosure_enabled
                        && deps.model.command_completion_event_id().is_none()
                    {
                        crate::native_tools::candidate(&pinned_context, &request)
                    } else {
                        None
                    };
                    let observation = request.observation.clone();
                    let correction_fence = observation.as_ref().and_then(|context| {
                        crate::model_observability::correction::CorrectionFence::new(
                            context, session,
                        )
                    });
                    let mut correction_projection =
                        crate::model_observability::correction::CorrectionProjection::new(
                            observation.clone(),
                            correction_fence.clone(),
                            &request.messages,
                        );
                    let mut protocol_correction = state
                        .pending_protocol_correction
                        .take()
                        .and_then(|pending| {
                            let marker = match pending.reason {
                                ProtocolCorrectionReason::EmptyResponse => Some(format!(
                                    "runtime-empty-end-turn-retry-{turn_id}-{}",
                                    state.empty_end_turn_retries
                                )),
                                ProtocolCorrectionReason::TruncatedOutput => Some(format!(
                                    "runtime-truncated-turn-retry-{turn_id}-{}",
                                    state.truncated_turn_retries
                                )),
                                ProtocolCorrectionReason::InvalidToolArguments => Some(format!(
                                    "runtime-invalid-tool-arguments-retry-{turn_id}-{}",
                                    state.invalid_tool_argument_retries
                                )),
                                ProtocolCorrectionReason::GoalControlMissing => {
                                    Some(format!("goal-control-correction-{turn_id}"))
                                }
                                ProtocolCorrectionReason::CompletionInterpretation
                                | ProtocolCorrectionReason::ToolChoiceFallback => None,
                            };
                            let cue_present = if let Some(marker) = marker {
                                request.messages.iter().any(|message| {
                                    message.role == ChatRole::SystemEvent
                                        && message.message_id == marker
                                })
                            } else {
                                match pending.reason {
                                    ProtocolCorrectionReason::CompletionInterpretation => {
                                        completion_only
                                            && state.completion_protocol_retries > 0
                                            && request
                                                .messages
                                                .iter()
                                                .any(|message| message.role == ChatRole::System)
                                    }
                                    ProtocolCorrectionReason::ToolChoiceFallback => {
                                        require_tool_choice
                                            && state.required_tool_choice_rejected
                                            && matches!(
                                                request.tool_choice,
                                                crate::chat::ToolChoice::Auto
                                            )
                                    }
                                    _ => false,
                                }
                            };
                            pending.project(
                                observation.clone(),
                                correction_fence.clone(),
                                cue_present,
                            )
                        });
                    let display_id = mixed.then(&mut state.mint);
                    let sources =
                        mixed.then(|| Box::new(crate::openui::Sources::request(&request)));
                    if display_capable && !completion_only {
                        sink.begin_display(
                            display_id.as_deref().unwrap_or_default(),
                            turn_id,
                            sources.as_deref(),
                        );
                    }
                    let dial_result = if completion_only {
                        dial_request(deps.model, request, &mut crate::seam::NullTurnSink).await
                    } else {
                        dial_request(deps.model, request, sink).await
                    };
                    if dial_result.is_ok()
                        && let Some(projection) = &mut correction_projection
                    {
                        projection.model_returned();
                    }
                    if let Some(correction) = &mut protocol_correction {
                        correction.dial_result(dial_result.is_ok());
                    }
                    let speculative_outcome = deps.model.take_speculative_input_outcome();
                    let speculative_aborted = matches!(
                        speculative_outcome,
                        Some(
                            crate::content_safety::SpeculativeInputOutcome::Rejected { .. }
                                | crate::content_safety::SpeculativeInputOutcome::Unavailable(_)
                        )
                    );
                    call_budget::settle_model_with_outcome(
                        deps,
                        session,
                        budget,
                        &dial_result,
                        speculative_aborted,
                    )
                    .await?;
                    match speculative_outcome {
                        Some(crate::content_safety::SpeculativeInputOutcome::Allowed) => {
                            if let Some(permit) = active_pending_input_permit(session) {
                                clear_pending_safety_status(session, &permit.message_id);
                            }
                        }
                        Some(crate::content_safety::SpeculativeInputOutcome::Rejected {
                            decision,
                        }) => {
                            return Ok(PhaseResult::Complete(Some(
                                finish_speculative_input_abort(
                                    session,
                                    SpeculativeAbortOutcome::Rejected { decision },
                                    sink,
                                ),
                            )));
                        }
                        Some(crate::content_safety::SpeculativeInputOutcome::Unavailable(err)) => {
                            return Ok(PhaseResult::Complete(Some(
                                finish_speculative_input_abort(
                                    session,
                                    SpeculativeAbortOutcome::Unavailable(err),
                                    sink,
                                ),
                            )));
                        }
                        None => {}
                    }
                    if require_tool_choice
                        && !state.required_tool_choice_rejected
                        && dial_result
                            .as_ref()
                            .err()
                            .is_some_and(rejects_required_tool_choice)
                    {
                        sink.on_turn_discarded();
                        // Some compatible gateways reject `required`. Keep the single
                        // tool exposed and retry once with normal tool selection;
                        // this failed request has already been conservatively charged.
                        state.required_tool_choice_rejected = true;
                        state.pending_protocol_correction = PendingProtocolCorrection::open(
                            observation.clone(),
                            correction_fence.clone(),
                            ProtocolCorrectionReason::ToolChoiceFallback,
                        );
                        return Ok(PhaseResult::Complete(None));
                    }
                    if !state.context_limit_retried_this_step
                        && dial_result.as_ref().err().is_some_and(|error| {
                            error.error_code
                                == Some(
                                    desk_utils::error::DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED
                                        .code(),
                                )
                        })
                        && session.conversation.iter().any(|m| {
                            m.role != ChatRole::System && m.turn_id.as_deref() != Some(turn_id)
                        })
                    {
                        sink.on_turn_discarded();
                        let effective = pinned_context.effective_input_limit_tokens();
                        let permille = session
                            .context_usage_basis
                            .as_ref()
                            .map_or(crate::token_estimate::DEFAULT_CALIBRATION_PERMILLE, |b| {
                                b.calibration_permille()
                            });
                        let last_est = request_projection
                            .as_ref()
                            .map(|_| {
                                crate::token_estimate::apply_calibration(
                                    assembled_request_cost,
                                    permille,
                                )
                            })
                            .unwrap_or(effective);
                        let fallback = effective.min(last_est.saturating_mul(80) / 100).max(1);
                        state.context_limit_retried_this_step = true;
                        state.context_limit_fallback_budget = Some(fallback);
                        return Ok(PhaseResult::Complete(None));
                    }
                    let turn = dial_result?;
                    state.context_limit_retried_this_step = false;
                    state.context_limit_fallback_budget = None;
                    model_controls.retain_exported(
                        turn.provider_meta.data_envelope.as_ref(),
                        control_export_authorization.as_deref(),
                    );
                    model_controls.retain_called_targets(&session.ui_references, &turn.tool_calls);
                    let advertised_count = owned_exposed.len();
                    let mut recovered_names = HashSet::new();
                    for tool in recovery_tools.as_deref().unwrap_or_default() {
                        if turn.tool_calls.iter().any(|call| call.name == tool.name())
                            && recovered_names.insert(tool.name().to_owned())
                        {
                            let mut spec = tool.spec.clone();
                            crate::ui_model_ids::project_tool(&mut spec);
                            model_tool_definitions.insert(spec.name.clone(), spec);
                            owned_exposed.push(tool.clone());
                        }
                    }
                    let tool_batch = crate::model_observability::tool::ToolBatch::new(
                        observation.clone(),
                        &turn.tool_calls,
                        &model_tool_definitions,
                    );
                    if let Some(current_input_revision) =
                        input_revision_advanced(deps, session).await?
                    {
                        return Ok(PhaseResult::Complete(Some(LoopOutcome::Superseded {
                            previous_input_revision: session.input_revision,
                            current_input_revision,
                        })));
                    }
                    ensure_lease_healthy(deps).await?;
                    session.record_step(turn.usage);
                    if completion_only
                        && (!turn.tool_calls.is_empty()
                            || crate::command_completion::contains_tool_invocation(&turn.text))
                    {
                        if let Some(context) = &observation {
                            context.output(
                                crate::model_observability::OutputOutcome::InvalidStructuredOutput,
                                crate::model_observability::tool::now_ms(),
                            );
                        }
                        if let Some(correction) = &mut protocol_correction {
                            correction.check(ProtocolCorrectionCheck::Rejected);
                        }
                        if state.completion_protocol_retries >= 1 {
                            return Err(crate::command_completion::invalid_interpretation_error());
                        }
                        state.completion_protocol_retries += 1;
                        state.pending_protocol_correction = PendingProtocolCorrection::open(
                            observation.clone(),
                            correction_fence.clone(),
                            ProtocolCorrectionReason::CompletionInterpretation,
                        );
                        return Ok(PhaseResult::Complete(None));
                    }

                    // Reasoning models may spend the entire completion allowance on opaque
                    // reasoning and return neither user-visible text nor a tool call. Treat
                    // that as an actionable configuration failure instead of the generic
                    // retryable truncation: retrying the same budget is deterministic churn.
                    if turn.stop_reason == crate::chat::StopReason::MaxTokens
                        && turn.provider_meta.reasoning_observed
                        && turn.text.trim().is_empty()
                        && turn.tool_calls.is_empty()
                    {
                        if deps.content_safety.is_enforced() {
                            sink.on_turn_retracted(StreamRetractionReason::Incomplete, None);
                        } else {
                            sink.on_turn_discarded();
                        }
                        if let Some(context) = &observation {
                            context.output(
                                crate::model_observability::OutputOutcome::OutputTruncated,
                                crate::model_observability::tool::now_ms(),
                            );
                        }
                        if let Some(correction) = &mut protocol_correction {
                            correction.check(ProtocolCorrectionCheck::Rejected);
                        }
                        return Err(reasoning_output_budget_error());
                    }

                    if turn.stop_reason == crate::chat::StopReason::EndTurn
                        && turn.text.trim().is_empty()
                        && turn.tool_calls.is_empty()
                    {
                        let will_retry = state.empty_end_turn_retries < 1;
                        if will_retry || !deps.content_safety.is_enforced() {
                            sink.on_turn_discarded();
                        } else {
                            sink.on_turn_retracted(StreamRetractionReason::Incomplete, None);
                        }
                        if let Some(context) = &observation {
                            context.output(
                                crate::model_observability::OutputOutcome::EmptyResponse,
                                crate::model_observability::tool::now_ms(),
                            );
                        }
                        if let Some(correction) = &mut protocol_correction {
                            correction.check(ProtocolCorrectionCheck::Rejected);
                        }
                        if !will_retry {
                            return Err(empty_end_turn_recovery_error());
                        }
                        state.empty_end_turn_retries += 1;
                        state.pending_protocol_correction = PendingProtocolCorrection::open(
                            observation.clone(),
                            correction_fence.clone(),
                            ProtocolCorrectionReason::EmptyResponse,
                        );
                        return Ok(PhaseResult::Complete(None));
                    }

                    let disposition = match classify_model_turn(&turn) {
                        Ok(disposition) => {
                            tool_batch.protocol(None);
                            if let Some(projection) = &mut correction_projection {
                                projection.response(
                                    &tool_batch,
                                    matches!(
                                        disposition,
                                        TurnDisposition::InvokeTools | TurnDisposition::Answer
                                    ),
                                );
                            }
                            disposition
                        }
                        Err(error) => {
                            if let Some(correction) = &mut protocol_correction {
                                correction.check(ProtocolCorrectionCheck::Rejected);
                            }
                            tool_batch.protocol(Some(&error));
                            if let Some(projection) = &mut correction_projection {
                                projection.response(
                                    &tool_batch,
                                    matches!(
                                        error,
                                        crate::chat::ModelTurnError::InvalidToolArguments { .. }
                                    ),
                                );
                            }
                            if let Some(context) = &observation {
                                context.output(
                        if matches!(
                            error,
                            crate::chat::ModelTurnError::InvalidToolArguments { .. }
                        ) {
                            crate::model_observability::OutputOutcome::InvalidStructuredOutput
                        } else {
                            crate::model_observability::OutputOutcome::InvalidProtocol
                        },
                        crate::model_observability::tool::now_ms(),
                    );
                            }
                            let will_retry = session.surface
                                == crate::session::AgentSessionSurface::AiAgent
                                && matches!(
                                    error,
                                    crate::chat::ModelTurnError::InvalidToolArguments { .. }
                                )
                                && state.invalid_tool_argument_retries < 1;
                            if will_retry || !deps.content_safety.is_enforced() {
                                sink.on_turn_discarded();
                            } else {
                                sink.on_turn_retracted(StreamRetractionReason::Incomplete, None);
                            }
                            if will_retry {
                                state.invalid_tool_argument_retries += 1;
                                state.pending_protocol_correction = PendingProtocolCorrection::open(
                                    observation.clone(),
                                    correction_fence.clone(),
                                    ProtocolCorrectionReason::InvalidToolArguments,
                                );
                                return Ok(PhaseResult::Complete(None));
                            }
                            return Ok(PhaseResult::Complete(Some(LoopOutcome::ProtocolError(
                                error,
                            ))));
                        }
                    };
                    if matches!(
                        disposition,
                        TurnDisposition::Discard | TurnDisposition::ContextWindowExceeded
                    ) {
                        let will_retry = disposition == TurnDisposition::Discard
                            && state.truncated_turn_retries < 1;
                        if will_retry || !deps.content_safety.is_enforced() {
                            sink.on_turn_discarded();
                        } else {
                            sink.on_turn_retracted(StreamRetractionReason::Incomplete, None);
                        }
                        if let Some(context) = &observation {
                            context.output(
                                if disposition == TurnDisposition::Discard {
                                    crate::model_observability::OutputOutcome::OutputTruncated
                                } else {
                                    crate::model_observability::OutputOutcome::ContextLimit
                                },
                                crate::model_observability::tool::now_ms(),
                            );
                        }
                        if let Some(correction) = &mut protocol_correction {
                            correction.check(ProtocolCorrectionCheck::Rejected);
                        }
                        if will_retry {
                            state.truncated_turn_retries += 1;
                            state.pending_protocol_correction = PendingProtocolCorrection::open(
                                observation.clone(),
                                correction_fence.clone(),
                                ProtocolCorrectionReason::TruncatedOutput,
                            );
                            return Ok(PhaseResult::Complete(None));
                        }
                        return Ok(PhaseResult::Complete(Some(match disposition {
                            TurnDisposition::Discard => LoopOutcome::Truncated,
                            TurnDisposition::ContextWindowExceeded => {
                                LoopOutcome::ContextWindowExceeded
                            }
                            _ => unreachable!("only non-actionable dispositions enter this branch"),
                        })));
                    }

                    if !session.protocol_replay_fits(
                        turn.provider_meta.replay.as_ref(),
                        &request_message_ids,
                        tool_view
                            .as_deref()
                            .is_some_and(crate::native_tools::ToolView::native),
                    ) {
                        sink.on_turn_retracted(StreamRetractionReason::Incomplete, None);
                        return Err(model_context_error(
                            crate::model_context::ModelContextError::ProtectedReplayUnsafe(
                                "Provider replay storage limit".into(),
                            ),
                        ));
                    }
                    let final_display_reasoning = turn
                        .provider_meta
                        .display_reasoning
                        .as_deref()
                        .and_then(crate::reasoning_display::bounded);
                    if turn.provider_meta.reasoning_projection_conflict
                        || !sink.verify_reasoning_projection(final_display_reasoning.as_deref())
                    {
                        let error = AgentError {
                            kind: AgentErrorKind::Internal,
                            message: "Model reasoning stream conflicted with the final response"
                                .into(),
                            retryable: false,
                            safe_for_model: false,
                            error_code: None,
                        };
                        sink.on_turn_retracted(
                            StreamRetractionReason::Incomplete,
                            Some(error.clone()),
                        );
                        return Err(error);
                    }
                    let deferred_safety_context = match deps.content_safety {
                        ContentSafetyMode::Enforced { ref context, .. }
                            if context.async_output_review_enabled
                                && disposition == TurnDisposition::Answer
                                && turn.tool_calls.is_empty()
                                && !adjustment
                                && !completion_only
                                && session.surface == AgentSessionSurface::AiAgent
                                && matches!(
                                    session.agent_role,
                                    crate::subagent::AgentRole::Main
                                )
                                && session.trigger_origin.admits_interactive_requests() =>
                        {
                            Some(context)
                        }
                        _ => None,
                    };
                    let safety_decision = if deferred_safety_context.is_some() {
                        ContentSafetyDecision::Allow
                    } else {
                        match review_model_turn(deps, &turn).await {
                            Ok(decision) => decision,
                            Err(error) => {
                                sink.on_turn_retracted(
                                    StreamRetractionReason::SafetyUnavailable,
                                    Some(error.clone()),
                                );
                                return Ok(PhaseResult::Complete(Some(
                                    LoopOutcome::ContentSafetyUnavailable(error),
                                )));
                            }
                        }
                    };
                    ensure_lease_healthy(deps).await?;
                    if safety_decision != ContentSafetyDecision::Allow {
                        if let Some(context) = &observation {
                            context.output(
                                crate::model_observability::OutputOutcome::PolicyRejected,
                                crate::model_observability::tool::now_ms(),
                            );
                        }
                        let mut staged = session.clone_boxed();
                        staged.clear_pending_owner_images(&delivered_owner_image_ids);
                        append_refusal_placeholder(&mut staged, &mut (state.mint), safety_decision);
                        reconcile_seen_events_on_save(
                            &mut staged,
                            &request_message_ids,
                            &recalled_history_ids,
                            &authorized_shown_pending_ids,
                            true,
                        );

                        deps.session_seam.save(&mut staged).await?;
                        std::mem::swap(session, &mut staged);
                        sink.on_turn_retracted(
                            retraction_reason(safety_decision),
                            Some(content_blocked_error()),
                        );
                        return Ok(PhaseResult::Complete(Some(LoopOutcome::ContentRejected(
                            safety_decision,
                        ))));
                    }

                    if let Some(context) = &observation {
                        context.output(
                            crate::model_observability::OutputOutcome::Accepted,
                            crate::model_observability::tool::now_ms(),
                        );
                    }
                    if let Some(correction) = &mut protocol_correction {
                        let passed = match correction.reason {
                            ProtocolCorrectionReason::GoalControlMissing => {
                                turn.tool_calls.len() == 1
                                    && turn.tool_calls[0].name == crate::tool_names::GOAL_CONTROL
                            }
                            _ => true,
                        };
                        correction.check(if passed {
                            ProtocolCorrectionCheck::Passed
                        } else {
                            ProtocolCorrectionCheck::Rejected
                        });
                    }

                    let tools: ToolPhase<'a> = crate::future::phase(|| async move {
                        let exposed = owned_exposed[..advertised_count].iter().collect::<Vec<_>>();
                        let permission_candidates = owned_permission_candidates.as_slice();
                        let deferred_builtin_tools = owned_deferred_builtins.as_slice();
                        let _observation_preflight = _observation_preflight;
                        let _correction_projection = correction_projection;
                        let _protocol_correction = protocol_correction;
                        let mut display_sink = crate::device_display::DisplaySink::from_session(
                            sink,
                            session,
                            &request_devices,
                            Some(&turn.provider_meta.normalized_inputs),
                        );
                        let mut observed_sink = tool_batch.observe_sink(&mut display_sink);
                        let sink: &mut dyn TurnSink = &mut observed_sink;
                        // A failed response save can be followed by a successful turn
                        // settlement. Keep all response-derived state off the live session
                        // until the lease/version check and seen-task writes commit together.
                        // The physical request and its token charge already happened.
                        let mut staged = session.clone_boxed();
                        staged.clear_pending_owner_images(&delivered_owner_image_ids);
                        if let Some(projection) = request_projection {
                            let (handles, mut basis) = *projection;
                            if let Some(obs) = &turn.provider_meta.context_observation {
                                basis.apply_provider_observation(obs);
                            }
                            staged.delivered_handles = handles;
                            staged.context_usage_basis = Some(basis);
                            staged.cache_projection = turn.provider_meta.cache_projection.clone();
                            staged.latest_model_context =
                                turn.provider_meta.context_observation.clone();
                        }
                        if let Some(accepted) = accepted_tools {
                            accepted.apply(
                                &mut staged.model_context_state,
                                &mut staged.ui_references,
                            )?;
                        }
                        let projected_tool_events = sent_tool_outputs
                            .map(|items| {
                                let (outputs, visible) = *items;
                                staged.ui_references.commit_visible_ui(&visible);
                                apply_sent_tool_outputs(&mut staged.conversation, outputs)
                            })
                            .unwrap_or_default();
                        crate::conversation_attachment::model_read::mark_consumed(
                            &mut staged.conversation,
                            &request_message_ids,
                        );
                        let seen = crate::subagent::seen::accepted_tasks(&staged, &turn);
                        let response_message_id = display_id.unwrap_or_else(&mut state.mint);
                        let mut message = match disposition {
                            TurnDisposition::Answer => ChatMessage::text(
                                &response_message_id,
                                crate::chat::ChatRole::Assistant,
                                turn.text.clone(),
                            ),
                            TurnDisposition::InvokeTools => {
                                staged.advance_steering_phase();
                                staged.unadvertised_call_ids = turn
                                    .tool_calls
                                    .iter()
                                    .filter(|call| {
                                        recovered_names.contains(&call.name)
                                            || !model_tool_definitions.contains_key(&call.name)
                                    })
                                    .map(|call| call.id.clone())
                                    .collect();
                                staged.capability_disclosure.recovered_call_ids = turn
                                    .tool_calls
                                    .iter()
                                    .filter(|call| recovered_names.contains(&call.name))
                                    .map(|call| call.id.clone())
                                    .collect();
                                ChatMessage::agent_tool_calls_with_replay(
                                    &response_message_id,
                                    turn.text.clone(),
                                    turn.tool_calls.iter().map(|call| call.to_ref()).collect(),
                                    turn.provider_meta.replay.clone().expect(
                                        "classify_model_turn requires tool-call replay disposition",
                                    ),
                                )
                            }
                            _ => unreachable!("only actionable responses reach acceptance"),
                        }
                        .with_turn_id(staged.current_turn_id.clone().unwrap_or_default());
                        if let Some(prefix) = &turn.provider_meta.thinking_prefix {
                            staged
                                .thinking_prefix
                                .invalidated
                                .extend(prefix.invalidated.iter().cloned());
                            staged
                                .thinking_prefix
                                .bindings
                                .insert(response_message_id.clone(), prefix.request_prefix.clone());
                        }
                        message.set_label(turn.provider_meta.data_envelope.clone());
                        if disposition == TurnDisposition::Answer {
                            message.replay_disposition = turn.provider_meta.replay.clone();
                        } else {
                            message.normalized_inputs =
                                turn.provider_meta.normalized_inputs.clone();
                        }
                        message.reasoning = turn
                            .provider_meta
                            .display_reasoning
                            .as_deref()
                            .and_then(crate::reasoning_display::bounded);
                        if turn
                            .tool_calls
                            .iter()
                            .any(|call| crate::model_controls::is_control(&call.name))
                        {
                            message.model_controls = Some(Box::new(model_controls));
                        }
                        crate::native_tools::commit(&mut staged, tool_view, &response_message_id);
                        if display_capable {
                            crate::openui::Document::bind(&mut message, sources.as_deref());
                            sink.finish_display(&message.text);
                        }
                        let readable = message
                            .display
                            .as_ref()
                            .map(|_| crate::openui::readable(&message, &staged.conversation));
                        staged.conversation.push(message);
                        reconcile_seen_events_on_save(
                            &mut staged,
                            &request_message_ids,
                            &recalled_history_ids,
                            &authorized_shown_pending_ids,
                            disposition == TurnDisposition::Answer,
                        );
                        if adjustment && disposition == TurnDisposition::Answer {
                            // The decision pause and answer settle atomically at turn end.
                            let timeout =
                                if staged.trigger_origin == TriggerOrigin::GoalContinuation {
                                    Some(deps.session_seam.owner_question_timeout_ms().await?)
                                } else {
                                    None
                                };
                            let pause = crate::owner_question::publish_follow_up(
                                &mut staged,
                                turn_id,
                                (state.mint)(),
                                current_unix_ms(deps.clock)?,
                                timeout,
                            )?;
                            std::mem::swap(session, &mut staged);
                            return Ok(Some(LoopOutcome::DecisionRequested { pause }));
                        }
                        staged.prune_redundant_replay_dispositions();
                        if let Some(context) = deferred_safety_context {
                            deps.session_seam.stage_deferred_output_review(Some(
                                crate::content_safety::DeferredOutputReview {
                                    turn_id: turn_id.to_owned(),
                                    message_id: response_message_id.clone(),
                                    surface: context.surface,
                                    review_text: crate::reasoning_display::review_text(
                                        &turn.text,
                                        turn.provider_meta.display_reasoning.as_deref(),
                                    ),
                                    original_allowed_intent: context
                                        .original_allowed_intent
                                        .clone(),
                                },
                            ));
                        }
                        if let Err(error) =
                            deps.session_seam.save_response(&mut staged, &seen).await
                        {
                            if deferred_safety_context.is_some() {
                                deps.session_seam.stage_deferred_output_review(None);
                            }
                            return Err(error);
                        }
                        std::mem::swap(session, &mut staged);
                        drop(staged);
                        for (message_id, call_id, model_output) in projected_tool_events {
                            sink.on_tool_model_output(
                                &message_id,
                                &call_id,
                                model_output.as_deref(),
                            );
                        }
                        let calibrated_assembled_cost =
                            crate::token_estimate::apply_calibration(
                                assembled_request_cost,
                                session.context_usage_basis.as_ref().map_or(
                                    crate::token_estimate::DEFAULT_CALIBRATION_PERMILLE,
                                    |b| b.calibration_permille(),
                                ),
                            );
                        let mut attachment_read_budget = pinned_context
                            .effective_input_limit_tokens()
                            .saturating_sub(calibrated_assembled_cost.saturating_add(1024));
                        match disposition {
                            TurnDisposition::Answer => {
                                if session.trigger_origin == TriggerOrigin::GoalContinuation
                                    && !state.goal_correction_attempted
                                    && !session.turn_step_budget_exhausted(deps.max_steps_per_turn)
                                    && !session.focus_epoch.step_budget_exhausted()
                                {
                                    state.goal_correction_attempted = true;
                                    state.pending_protocol_correction =
                                        PendingProtocolCorrection::open(
                                            observation.clone(),
                                            correction_fence.clone(),
                                            ProtocolCorrectionReason::GoalControlMissing,
                                        );
                                    sink.on_partial_committed();
                                    sink.on_model_step_committed();
                                    return Ok(None);
                                }
                                if mixed {
                                    sink.display_answer(
                                        &response_message_id,
                                        turn_id,
                                        readable.as_deref().unwrap_or(&turn.text),
                                    );
                                } else {
                                    sink.on_answer_committed(
                                        readable.as_deref().unwrap_or(&turn.text),
                                    );
                                }
                                // Naming uses the current lease after the saved answer is visible.
                                title::generate(deps, session).await;
                                return Ok(Some(LoopOutcome::Answered(
                                    readable.unwrap_or(turn.text),
                                )));
                            }
                            TurnDisposition::Discard => {
                                unreachable!("discard returned before safety review")
                            }
                            TurnDisposition::ContextWindowExceeded => {
                                unreachable!("context-window stop returned before safety review")
                            }
                            TurnDisposition::InvokeTools => {
                                tool_batch.bind_message(&response_message_id);
                                if deps.content_safety.is_enforced() {
                                    sink.on_partial_committed();
                                }
                                sink.on_model_step_committed();

                                let mut tool_budget_error = None;
                                for call in &turn.tool_calls {
                                    if let Err(error) =
                                        call_budget::charge_tool(deps, session, turn_id, call).await
                                    {
                                        tool_budget_error = Some(error);
                                        break;
                                    }
                                }
                                if let Some(error) = tool_budget_error {
                                    for call in &turn.tool_calls {
                                        append_internal_tool_result(
                                            session,
                                            turn.provider_meta.data_envelope.as_ref(),
                                            (state.mint)(),
                                            &call.id,
                                            &crate::model_content::ModelContent::constant(
                                                "not executed: call budget admission failed before dispatch",
                                            ),
                                            ServerResultSource::ToolBudgetAdmissionFailed,
                                        )?;
                                    }
                                    deps.session_seam.save(session).await?;
                                    for call in &turn.tool_calls {
                                        finish_tool(session, &call.id, false, sink);
                                    }
                                    return Err(error);
                                }

                                let forget_targets = if session.surface
                                    == AgentSessionSurface::AiAgent
                                    && session.uses_owner_agent_data()
                                {
                                    match crate::ai_agent::data_tools::prepare_memory_batch(
                                        &turn.tool_calls,
                                        &session.ui_references,
                                    ) {
                                        Ok(targets) => targets,
                                        Err(error) => {
                                            for call in &turn.tool_calls {
                                                append_internal_tool_result(
                                                    session,
                                                    turn.provider_meta.data_envelope.as_ref(),
                                                    (state.mint)(),
                                                    &call.id,
                                                    &call_text(
                                                        call,
                                                        turn.provider_meta.data_envelope.as_ref(),
                                                        crate::model_content::ToolError::validation(&error)
                                                            .reason()
                                                            .into(),
                                                    ),
                                                    ServerResultSource::MemoryBatchRejected,
                                                )?;
                                            }
                                            session.advance_steering_phase();
                                            deps.session_seam.save(session).await?;
                                            for call in &turn.tool_calls {
                                                finish_tool(session, &call.id, false, sink);
                                            }
                                            return Ok(None);
                                        }
                                    }
                                } else {
                                    None
                                };

                                if let Some(targets) = forget_targets {
                                    let prior_invocations = state.repeats.add(
                                        crate::tool_names::MEMORY_MANAGE,
                                        turn.tool_calls.len(),
                                    );
                                    let originally_exposed = exposed.iter().any(|tool| {
                                        tool.name() == crate::tool_names::MEMORY_MANAGE
                                    });
                                    return crate::future::phase(|| {
                                        agent_data::dispatch_forget(
                                            deps,
                                            session,
                                            &turn.tool_calls,
                                            &targets,
                                            &response_message_id,
                                            originally_exposed,
                                            prior_invocations,
                                            &tool_batch,
                                            sink,
                                        )
                                    })
                                    .await;
                                }

                                if turn.tool_calls.len() != 1
                                    && turn.tool_calls.iter().any(|call| {
                                        call.name == crate::tool_names::ASK_USER
                                            || call.name == crate::tool_names::GOAL_CONTROL
                                            || call.name == crate::tool_names::GOAL_REQUEST
                                    })
                                {
                                    for call in &turn.tool_calls {
                                        append_internal_tool_result(
                                            session,
                                            turn.provider_meta.data_envelope.as_ref(),
                                            (state.mint)(),
                                            &call.id,
                                            &crate::model_content::ModelContent::constant(
                                                "not executed: ask_user, goal control or goal opening must be the only tool in its model response",
                                            ),
                                            ServerResultSource::GoalControlBatchRejected,
                                        )?;
                                    }
                                    session.advance_steering_phase();
                                    deps.session_seam.save(session).await?;
                                    for call in &turn.tool_calls {
                                        finish_tool(session, &call.id, false, sink);
                                    }
                                    return Ok(None);
                                }

                                let mut prior_ui_writes = Vec::new();
                                if let Some(outcome) = crate::future::checked_boxed(|| {
                                    step_calls::run(
                                        deps,
                                        session,
                                        turn_id,
                                        step_calls::StepCalls {
                                            history_key: Some(history_policy.key()),
                                            calls: &turn.tool_calls,
                                            parent_envelope: turn
                                                .provider_meta
                                                .data_envelope
                                                .as_ref(),
                                            response_message_id: &response_message_id,
                                            request_message_ids: &request_message_ids,
                                            exposed: &exposed,
                                            owned_exposed: &owned_exposed,
                                            raw_provider_exposed: &raw_provider_exposed,
                                            model_tool_definitions: &model_tool_definitions,
                                            disclosure_enabled,
                                            authority: &authority,
                                            request_devices: &request_devices,
                                            selected_reads: &selected_reads,
                                            step_inventory: &step_inventory,
                                            permission_candidates,
                                            deferred_builtin_tools,
                                            pinned_context: &pinned_context,
                                            skill_catalog: &skill_catalog,
                                            planning_goal: &planning_goal,
                                            tool_batch: &tool_batch,
                                            continuation: false,
                                            prior_ui_writes: &mut prior_ui_writes,
                                            finalization: Some(step_calls::FinalizationContext {
                                                issuing_text: readable
                                                    .as_deref()
                                                    .unwrap_or(&turn.text),
                                                adjustment,
                                                recalled_history_ids: &recalled_history_ids,
                                                authorized_shown_pending_ids:
                                                    &authorized_shown_pending_ids,
                                            }),
                                        },
                                        0,
                                        None,
                                        &mut attachment_read_budget,
                                        state,
                                        sink,
                                    )
                                })
                                .await?
                                {
                                    return Ok(Some(outcome));
                                }
                                session.advance_steering_phase();
                                deps.session_seam.save(session).await?;
                                tool_batch.correction_feedback(correction_fence);
                                // Loop again with the tool results in context.
                            }
                        }
                        Ok(None)
                    });
                    Ok(PhaseResult::Ready(tools))
                });
                Ok(PhaseResult::Ready(model))
            });
            Ok(PhaseResult::Ready(context))
        });
        Ok(PhaseResult::Ready(runtime))
    });
    Ok(PhaseResult::Ready(prompt))
}

// Move the owned request into the existing model future outside the driver frame.
#[inline(never)]
pub(super) fn dial_request<'a>(
    model: &'a dyn ModelSeam,
    request: Box<ModelRequest>,
    sink: &'a mut dyn TurnSink,
) -> Pin<Box<dyn Future<Output = Result<crate::chat::ModelTurn, AgentError>> + 'a>> {
    model.call(*request, sink)
}

/// A runtime notice for one request, registered under `parent`.
fn runtime_notice(
    id: &str,
    content: &crate::model_content::ModelContent,
    parent: Option<&desk_agent_protocol::data_lineage::DataEnvelope>,
    source: crate::model_message_labels::ServerResultSource,
) -> Result<ChatMessage, AgentError> {
    ChatMessage::from_content(
        ChatRole::SystemEvent,
        id,
        content,
        crate::model_content::Labelling {
            issuing: parent,
            call_id: id,
            source,
            request_only: true,
        },
    )
}

pub(super) fn collect_recalled_history_ids(
    messages: &[ChatMessage],
    request_message_ids: &HashSet<String>,
) -> HashSet<String> {
    let mut recalled = HashSet::new();
    for message in messages {
        if !request_message_ids.contains(&message.message_id)
            || message.role != ChatRole::Tool
            || message.tool_ok != Some(true)
        {
            continue;
        }
        let is_history_page = match message.data_envelope.as_ref() {
            Some(env) => {
                env.provenance.source_provider_id == crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
                    && env.provenance.source_tool_name
                        == crate::tool_names::CONVERSATION_LOAD_HISTORY
            }
            None => message.tool_call_id.as_deref().is_some_and(|call_id| {
                messages.iter().any(|caller| {
                    request_message_ids.contains(&caller.message_id)
                        && caller.role == ChatRole::Assistant
                        && caller.tool_calls.iter().any(|call| {
                            call.id == call_id
                                && call.name == crate::tool_names::CONVERSATION_LOAD_HISTORY
                        })
                })
            }),
        };
        if !is_history_page {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&message.text) else {
            continue;
        };
        let Some(entries) = value.get("messages").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for entry in entries {
            if let Some(id) = entry.get("message_id").and_then(serde_json::Value::as_str) {
                recalled.insert(id.to_owned());
            }
        }
    }
    recalled
}

pub(super) fn reconcile_seen_events_on_save(
    session: &mut crate::session::PersistedAgentSession,
    request_message_ids: &HashSet<String>,
    recalled_history_ids: &HashSet<String>,
    authorized_shown_pending_ids: &[String],
    turn_ending: bool,
) {
    if session.pending_model_events.is_empty() && session.pending_auto_triggers.is_empty() {
        return;
    }
    let mut delivered_body = if recalled_history_ids.is_empty() {
        None
    } else {
        let mut union = request_message_ids.clone();
        union.extend(recalled_history_ids.iter().cloned());
        Some(union)
    };
    let body_ref = delivered_body.as_ref().unwrap_or(request_message_ids);
    let mut seen_all = if authorized_shown_pending_ids.is_empty() {
        None
    } else {
        let mut union = body_ref.clone();
        union.extend(authorized_shown_pending_ids.iter().cloned());
        Some(union)
    };
    let seen_ref = seen_all.as_ref().unwrap_or(body_ref);
    session.clear_pending_model_events(seen_ref);
    session.clear_reacted_auto_triggers(if turn_ending { seen_ref } else { body_ref });
    let _ = (&mut delivered_body, &mut seen_all);
}

#[inline(never)]
fn apply_sent_tool_outputs(
    conversation: &mut [ChatMessage],
    items: Vec<(String, crate::chat::SentModelOutput)>,
) -> Vec<(String, String, Option<String>)> {
    let mut events = Vec::new();
    for (message_id, output) in items {
        let Some(message) = conversation.iter_mut().find(|message| {
            message.message_id == message_id
                && !message
                    .sent_model_output
                    .as_ref()
                    .is_some_and(crate::chat::SentModelOutput::is_frozen)
        }) else {
            continue;
        };
        let previous_projected = message
            .sent_model_output
            .as_ref()
            .and_then(crate::chat::SentModelOutput::projected_text)
            .map(str::to_owned);
        let next_projected = output.projected_text().map(str::to_owned);
        // Only emit a WS correction event when visible model output differs
        // from what was already pushed (including `PreviewProjected -> Identical`
        // emitting `None` to clear stale preview text).
        if previous_projected != next_projected
            && let Some(call_id) = message.tool_call_id.as_deref()
        {
            events.push((message_id, call_id.to_owned(), next_projected));
        }
        message.sent_model_output = Some(output);
    }
    events
}

struct PendingOwnerImageDelivery {
    delivered_ids: Vec<String>,
    stale_ids: Vec<String>,
    blocked_decision: Option<ContentSafetyDecision>,
}

/// Loads pending owner-uploaded images outside session JSON, reviews each one,
/// and injects allowed pixels into the matching original user message on the
/// request view only (never into `runtime-latest-input-*` copies).
#[inline(never)]
async fn deliver_pending_owner_images(
    deps: &LoopDeps<'_>,
    session: &PersistedAgentSession,
    request: &mut ModelRequest,
) -> Result<PendingOwnerImageDelivery, AgentError> {
    use crate::conversation_attachment::{AttachmentSource, ContentKind};
    let pending = session.pending_owner_images.clone();
    let policy = deps.model.model_egress_policy()?;
    let present_user_message_ids: HashSet<String> = request
        .messages
        .iter()
        .filter(|msg| {
            msg.role == ChatRole::User && !msg.message_id.starts_with("runtime-latest-input-")
        })
        .map(|msg| msg.message_id.clone())
        .collect();

    let mut loaded_by_message: std::collections::BTreeMap<
        String,
        Vec<(String, desk_agent_protocol::data_lineage::DataEnvelope)>,
    > = std::collections::BTreeMap::new();
    let mut delivered_ids = Vec::new();
    let mut stale_ids = Vec::new();
    let mut total_count = 0usize;
    let mut total_bytes = 0usize;

    for entry in &pending {
        if !present_user_message_ids.contains(&entry.message_id)
            || total_count >= crate::image_input::MAX_IMAGES_PER_REQUEST
        {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        }
        let part = match deps
            .session_seam
            .read_attachment(session, &entry.attachment_id, false)
            .await
        {
            Ok(part) => part,
            Err(error) if error.retryable => return Err(error),
            Err(_) => {
                stale_ids.push(entry.attachment_id.clone());
                continue;
            }
        };
        if part.metadata.kind != ContentKind::Image
            || !matches!(part.metadata.source, AttachmentSource::OwnerUpload { .. })
            || part.metadata.image_source.is_some()
            || part.metadata.verify(&part.content).is_err()
        {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        }
        let Some(envelope) = part.metadata.source_envelope.as_ref() else {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        };
        if envelope.validate().is_err()
            || policy
                .as_ref()
                .is_some_and(|active| !active.has_gateway_authority(envelope))
        {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        }
        let data_url = crate::conversation_attachment::upload::format_image_data_url(
            &part.metadata.media_type,
            &part.content,
        );
        let Ok(info) = crate::image_input::validate_image_data_url(&data_url) else {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        };
        let Some(next_bytes) = total_bytes.checked_add(info.decoded_bytes) else {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        };
        if next_bytes > crate::image_input::MAX_REQUEST_IMAGE_DECODED_BYTES {
            stale_ids.push(entry.attachment_id.clone());
            continue;
        }
        match review_image(deps, &data_url, &info.media_type).await {
            Ok(ContentSafetyDecision::Allow) => {
                total_count += 1;
                total_bytes = next_bytes;
                delivered_ids.push(entry.attachment_id.clone());
                loaded_by_message
                    .entry(entry.message_id.clone())
                    .or_default()
                    .push((data_url, envelope.clone()));
            }
            Ok(decision @ (ContentSafetyDecision::Block | ContentSafetyDecision::SafeRedirect)) => {
                // Clear every queued owner image from this batch so a blocked
                // image cannot re-trigger on subsequent text turns.
                return Ok(PendingOwnerImageDelivery {
                    delivered_ids: Vec::new(),
                    stale_ids: pending.into_iter().map(|item| item.attachment_id).collect(),
                    blocked_decision: Some(decision),
                });
            }
            Err(error) => return Err(error),
        }
    }

    if !loaded_by_message.is_empty() {
        // Pending owner images take request priority over older tool images so
        // total images never exceed MAX_IMAGES_PER_REQUEST.
        for msg in &mut request.messages {
            if !msg.image_data_urls.is_empty() {
                crate::image_input::remove_image(msg);
            }
        }
        for msg in &mut request.messages {
            if msg.role != ChatRole::User || msg.message_id.starts_with("runtime-latest-input-") {
                continue;
            }
            let Some(items) = loaded_by_message.remove(&msg.message_id) else {
                continue;
            };
            let mut urls = Vec::with_capacity(items.len());
            let mut envs = Vec::with_capacity(items.len());
            for (url, env) in &items {
                urls.push(url.clone());
                envs.push(env);
            }
            msg.set_images(urls);
            if let Some(derived) =
                crate::model_message_labels::multimodal_user_message_envelope(msg, &envs)?
            {
                msg.set_label(Some(derived));
            }
        }
    }

    Ok(PendingOwnerImageDelivery {
        delivered_ids,
        stale_ids,
        blocked_decision: None,
    })
}
