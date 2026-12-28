//! Provider compression and checkpoint acceptance under the host's
//! conditional session save.
use super::*;
use crate::chat::TokenUsage;

fn flush_auxiliary_usage(session: &mut PersistedAgentSession, pending: &mut Vec<TokenUsage>) {
    for usage in pending.drain(..) {
        session.record_auxiliary_usage(usage);
    }
}

fn build_compression_request(
    deps: &LoopDeps<'_>,
    conversation_id: &str,
    plan: &crate::model_context::CompressionPlan,
    messages: Vec<ChatMessage>,
) -> Box<ModelRequest> {
    Box::new(ModelRequest {
        observation: deps.model.observation_context(
            crate::model_profile::ModelUseCase::ContextCompression,
            crate::model_observability::Origin::System,
        ),
        messages,
        tools: Vec::new(),
        tool_requirements: crate::model_capability::ModelRequirements::TEXT_ONLY,
        tool_choice: crate::chat::ToolChoice::None,
        response_format: crate::prompt::ResponseFormatSpec::JsonObject,
        use_case: crate::model_profile::ModelUseCase::ContextCompression,
        thinking_prefix: None,
        protected_replay_message_ids: Default::default(),
        context_conversation_id: Some(conversation_id.to_owned()),
        pinned_source_context_key: None,
        ui_references: None,
        result_locators: Default::default(),
        native_tools: None,
        previous_cache_projection: None,
        delegation_call: None,
        preparation: None,
        agent_data: None,
        timing: Default::default(),
        compression_identity: None,
        issue_reply: None,
        caller_output_hard_cap: Some(i64::from(plan.policy.summary_max_output_tokens)),
        custom_redaction: crate::redaction::custom::installed(),
        known_secrets: deps.known_secrets.clone(),
        recovery_tools: None,
        issued_call_ids: Default::default(),
        authorization_history: None,
        speculative_input_permit: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_checkpoint(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    turn_id: &str,
    pinned_context: &mut crate::model_context::PinnedContextPolicy,
    compression_attempted: &mut HashSet<String>,
    template: &ModelRequest,
    unavailable_attachment_ids: &std::collections::BTreeSet<String>,
    sink: &mut dyn TurnSink,
    planning_policy: &crate::model_context::PinnedContextPolicy,
    configuration_changed: bool,
    mut plan: Box<crate::model_context::CompressionPlan>,
    compatible_state: &crate::model_context::ModelContextState,
) -> Result<(), AgentError> {
    if configuration_changed {
        return Err(AgentError { kind: AgentErrorKind::InvalidInput,
            message: "The current model cannot fit this conversation, including its existing summary, tools and output reserve. Select a model with a larger context or explicitly compress using the previous compatible configuration. No history was removed.".into(),
            retryable: false, safe_for_model: true,
            error_code: Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_ITEM_TOO_LARGE.code()) });
    }
    use crate::seam::ContextCompressionFailureKind as FailureKind;
    // A turn whose lease is already known to be lost sends no paid summary
    // request. Later session changes are decided by the host's conditional
    // save of the checkpoint.
    if !lease_is_current(deps).await {
        return Err(report_context_compression_failure(
            deps.model,
            FailureKind::StaleContext,
            None,
            None,
        )
        .await);
    }

    // Run zero-cost protocol fit checks before minting compression identity or
    // reserving budget; if actual wire encoding exceeds the limit, drop the
    // oldest remaining group and retry until it fits or the required batch fails.
    let model_conversation = session.model_conversation();
    if plan.ui_references.is_none() {
        plan.project_with_ui_references(&model_conversation, &session.ui_references)
            .map_err(model_context_error)?;
    }
    let (authorized_input, request) = loop {
        let authorized_input = match deps.model.model_egress_policy()? {
            Some(policy) => match crate::model_context::authorize_compression_input(
                &policy,
                &plan,
                &model_conversation,
            ) {
                Ok(input) => Some(input),
                Err(_) => {
                    let audit_context = compression_audit_context(&plan, &deps.content_safety);
                    return Err(report_context_compression_failure(
                        deps.model,
                        FailureKind::StaleContext,
                        Some(audit_context),
                        None,
                    )
                    .await);
                }
            },
            None => None,
        };
        let messages = authorized_input.as_ref().map_or_else(
            || crate::model_context::compression_request_messages(&plan),
            |input| input.messages.clone(),
        );
        let mut request =
            build_compression_request(deps, &session.conversation_id, &plan, messages);
        if let Some(prepared) = deps.model.prepare_request(&request)? {
            if prepared.estimated_input_tokens > prepared.maximum_input_tokens
                || prepared.total_bytes > prepared.max_wire_bytes
            {
                match plan
                    .drop_oldest_for_request(&model_conversation, Some(template))
                    .map_err(model_context_error)?
                {
                    Some(smaller) => {
                        *plan = smaller;
                        continue;
                    }
                    None => {
                        prepared.require_fit()?;
                    }
                }
            }
            request.preparation = Some(Box::new(prepared));
        }
        break (authorized_input, request);
    };

    let audit_context = compression_audit_context(&plan, &deps.content_safety);
    let compression_identity = format!(
        "compression-{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                &session.conversation_id,
                session.input_revision,
                plan.generation,
                &plan.policy.source_context_key,
                &plan.covered_from_message_id,
                &plan.covered_through_message_id,
                plan.covered_message_count,
                &plan.summary_omitted_through_message_id,
            ))
            .map_err(|_| crate::subagent::invalid("compression identity cannot be encoded"))?
        )
    );
    if !compression_attempted.insert(compression_identity.clone()) {
        return Err(report_context_compression_failure(
            deps.model,
            FailureKind::AttemptExhausted,
            Some(audit_context),
            None,
        )
        .await);
    }
    // The attempt is spent before the durable provider-call path. The
    // manager seam's call fence is the cross-crash authority.

    deps.model.on_context_compression_started(
        plan.generation,
        plan.covered_message_count,
        plan.input_model_context_cost,
    );
    sink.on_context_compressing(turn_id, plan.generation);

    let mut attempt: u32 = 0;
    let mut current_request = request;
    let mut current_identity = compression_identity.clone();
    // Defer mutating `session.focus_epoch` until the retry loop exits so
    // `agent_data::prepare_request` on `summary-retry-1` still matches the
    // persisted session snapshot.
    let mut pending_usage = Vec::<TokenUsage>::new();
    let (turn, mut validated, compression_usage, compression_observation) = loop {
        let _observation_preflight = crate::model_observability::PreflightObservation::new(
            current_request.observation.clone(),
        );
        current_request.compression_identity = Some(current_identity.clone());
        if let Err(error) = crate::future::boxed(|| {
            agent_data::prepare_request(deps, session, &mut current_request)
        })
        .await
        {
            flush_auxiliary_usage(session, &mut pending_usage);
            return Err(error);
        }
        let budget = match call_budget::reserve_model(
            deps,
            session,
            &mut current_request,
            &current_identity,
            crate::subagent::reservation::DelegationCallKind::ContextSummary,
        )
        .await
        {
            Ok(budget) => budget,
            Err(error) => {
                flush_auxiliary_usage(session, &mut pending_usage);
                return Err(error);
            }
        };
        let mut compression_sink = crate::seam::NullTurnSink;
        let compression_observation = current_request.observation.clone();
        let dial_result =
            phases::dial_request(deps.model, current_request, &mut compression_sink).await;
        if let Err(error) = call_budget::settle_model(deps, session, budget, &dial_result).await {
            flush_auxiliary_usage(session, &mut pending_usage);
            return Err(error);
        }
        let turn = match dial_result {
            Ok(turn) => turn,
            Err(error) => {
                flush_auxiliary_usage(session, &mut pending_usage);
                let kind = compression_failure_for_provider_error(&error);
                return Err(report_context_compression_failure(
                    deps.model,
                    kind,
                    Some(audit_context),
                    None,
                )
                .await);
            }
        };
        let compression_usage = crate::seam::ContextCompressionProviderUsage {
            tokens: turn.usage,
            reasoning_tokens: turn.provider_meta.reasoning_tokens,
        };
        pending_usage.push(turn.usage);
        let disposition = match classify_model_turn(&turn) {
            Ok(disposition) => disposition,
            Err(_) => {
                flush_auxiliary_usage(session, &mut pending_usage);
                if let Some(context) = &compression_observation {
                    context.output(
                        crate::model_observability::OutputOutcome::InvalidProtocol,
                        crate::model_observability::tool::now_ms(),
                    );
                }
                return Err(report_context_compression_failure(
                    deps.model,
                    FailureKind::InvalidSchema,
                    Some(audit_context),
                    Some(compression_usage),
                )
                .await);
            }
        };
        let disposition_failure = match disposition {
            TurnDisposition::Answer if turn.tool_calls.is_empty() => None,
            TurnDisposition::Discard => Some(FailureKind::Truncated),
            TurnDisposition::ContextWindowExceeded => Some(FailureKind::InputTooLarge),
            TurnDisposition::Answer | TurnDisposition::InvokeTools => {
                Some(FailureKind::InvalidSchema)
            }
        };
        let (kind, correction) = if let Some(kind) = disposition_failure {
            if let Some(context) = &compression_observation {
                context.output(
                    match disposition {
                        TurnDisposition::Discard => {
                            crate::model_observability::OutputOutcome::OutputTruncated
                        }
                        TurnDisposition::ContextWindowExceeded => {
                            crate::model_observability::OutputOutcome::ContextLimit
                        }
                        _ => crate::model_observability::OutputOutcome::InvalidStructuredOutput,
                    },
                    crate::model_observability::tool::now_ms(),
                );
            }
            (kind, None)
        } else {
            let created_at = (deps.clock)();
            let provenance = match deps
                .model
                .context_compression_provenance(turn_id, &created_at)
            {
                Ok(provenance) => provenance,
                Err(error) => {
                    flush_auxiliary_usage(session, &mut pending_usage);
                    return Err(error);
                }
            };
            match crate::model_context::parse_validated_context_summary_diagnosed(
                &turn.text, &plan, provenance,
            ) {
                Ok(validated) => {
                    break (turn, validated, compression_usage, compression_observation);
                }
                Err(parse_err) => {
                    if let Some(context) = &compression_observation {
                        context.output(
                            crate::model_observability::OutputOutcome::InvalidStructuredOutput,
                            crate::model_observability::tool::now_ms(),
                        );
                    }
                    deps.model.on_context_compression_format_issue(
                        plan.generation,
                        attempt,
                        parse_err.issue,
                        turn.text.len(),
                        parse_err.had_code_fence,
                        &parse_err.detail,
                    );
                    (
                        compression_failure_for_context_error(&parse_err.error),
                        Some(parse_err.issue),
                    )
                }
            }
        };
        let recover_length = turn.stop_reason == crate::chat::StopReason::MaxTokens
            && turn.tool_calls.is_empty()
            && deps.model.supports_summary_length_recovery();
        if attempt == 0 && (correction.is_some() || recover_length) {
            if !lease_is_current(deps).await {
                flush_auxiliary_usage(session, &mut pending_usage);
                return Err(report_context_compression_failure(
                    deps.model,
                    FailureKind::StaleContext,
                    Some(audit_context),
                    Some(compression_usage),
                )
                .await);
            }
            let mut retry_messages = authorized_input.as_ref().map_or_else(
                || crate::model_context::compression_request_messages(&plan),
                |input| input.messages.clone(),
            );
            if let Some(issue) = correction {
                crate::model_context::append_compression_format_feedback(
                    &mut retry_messages,
                    issue,
                );
            } else if let Some(system) = retry_messages
                .first_mut()
                .filter(|m| m.role == ChatRole::System)
            {
                system.rewrite_instructions(format!("{}\nSERVER LENGTH CORRECTION: Return a shorter JSON summary. Keep every required field, constraints, outstanding actions, evidence sources, gaps and version changes. Prefer concise facts over quotations. Do not repeat raw tool output.",system.text));
            } else {
                flush_auxiliary_usage(session, &mut pending_usage);
                return Err(report_context_compression_failure(
                    deps.model,
                    kind,
                    Some(audit_context),
                    Some(compression_usage),
                )
                .await);
            }
            let mut retry_request =
                build_compression_request(deps, &session.conversation_id, &plan, retry_messages);
            let fits = match deps.model.prepare_request(&retry_request) {
                Ok(Some(prepared)) => {
                    let ok = prepared.estimated_input_tokens <= prepared.maximum_input_tokens
                        && prepared.total_bytes <= prepared.max_wire_bytes;
                    if ok {
                        retry_request.preparation = Some(Box::new(prepared));
                    }
                    ok
                }
                Ok(None) => true,
                Err(_) => false,
            };
            if fits {
                current_identity = format!("{compression_identity}:summary-retry-1");
                current_request = retry_request;
                attempt = 1;
                continue;
            }
        }
        flush_auxiliary_usage(session, &mut pending_usage);
        return Err(report_context_compression_failure(
            deps.model,
            kind,
            Some(audit_context),
            Some(compression_usage),
        )
        .await);
    };
    flush_auxiliary_usage(session, &mut pending_usage);
    if let Some(input) = &authorized_input {
        let policy = deps.model.model_egress_policy()?;
        if policy.as_ref().is_none_or(|policy| {
            crate::model_context::bind_context_summary_lineage(policy, &mut validated, &turn, input)
                .is_err()
        }) {
            return Err(report_context_compression_failure(
                deps.model,
                FailureKind::StaleContext,
                Some(audit_context),
                Some(compression_usage),
            )
            .await);
        }
    }
    let summary_context_cost = validated.summary_model_context_cost;
    let candidate = match serde_json::to_string(&validated.summary) {
        Ok(candidate) => candidate,
        Err(_) => {
            return Err(report_context_compression_failure(
                deps.model,
                FailureKind::InvalidSchema,
                Some(audit_context),
                Some(compression_usage),
            )
            .await);
        }
    };
    match review_context_summary(deps, candidate).await {
        Ok(ContentSafetyDecision::Allow) => {
            if let Some(context) = &compression_observation {
                context.output(
                    crate::model_observability::OutputOutcome::Accepted,
                    crate::model_observability::tool::now_ms(),
                );
            }
        }
        Ok(_) | Err(_) => {
            if let Some(context) = &compression_observation {
                context.output(
                    crate::model_observability::OutputOutcome::PolicyRejected,
                    crate::model_observability::tool::now_ms(),
                );
            }
            return Err(report_context_compression_failure(
                deps.model,
                FailureKind::UnsafeOutput,
                Some(audit_context),
                Some(compression_usage),
            )
            .await);
        }
    }
    let generation = plan.generation;
    let covered_message_count = plan.covered_message_count;
    let (mut next_state, mut view, final_context_cost) =
        match crate::model_context::apply_validated_checkpoint(
            &plan,
            validated,
            &session.model_conversation(),
            compatible_state,
            session.version,
        ) {
            Ok(value) => value,
            Err(_) => {
                return Err(report_context_compression_failure(
                    deps.model,
                    FailureKind::StaleContext,
                    Some(audit_context),
                    Some(compression_usage),
                )
                .await);
            }
        };
    if let Some(history) = compatible_state.tools(&view.policy_key)
        && let Some(entry) = next_state
            .entries
            .iter_mut()
            .find(|e| e.policy_key == view.policy_key)
    {
        entry.tools = history.checkpoint(
            &session.conversation,
            &plan.covered_through_message_id,
            &session.ui_references,
        );
        view.tools = entry.tools.clone();
    }
    let candidate_cp = next_state.checkpoint_for_key(&view.policy_key);
    let now_ms = if session.surface == crate::session::AgentSessionSurface::AiAgent {
        current_unix_ms(deps.clock)?
    } else {
        0
    };
    let mut preview_refs = session.ui_references.clone();
    preview_refs.register_message_ids(next_state.result_aliases())?;
    let preview_anchors = select_context_request_anchors(
        template,
        &view,
        session,
        plan.policy.history_context_tokens(),
    );
    let mut committed_omitted_anchors = Vec::new();
    let candidate_check = preview_anchors.and_then(|anchors| {
        committed_omitted_anchors = anchors.omitted_ids.clone();
        crate::work_state::observe_handoff_aliases(
            &mut preview_refs,
            candidate_cp,
            &anchors.omitted_ids,
        )?;
        crate::work_state::observe_pending_event_aliases(
            &mut preview_refs,
            &session.pending_model_events,
            &session.pending_auto_triggers,
        )?;
        let mut preview_template = template.clone();
        preview_template.ui_references = Some(preview_refs.clone());
        // Include `load_conversation_history` in the pre-commit rehearsal tool
        // list when it will be exposed after compaction (excluding Goal-control-only
        // or empty adjustment steps).
        let history_tool_name = crate::tool_names::CONVERSATION_LOAD_HISTORY;
        let is_goal_control_only = !preview_template.tools.is_empty()
            && preview_template.tools.iter().all(|spec| {
                deps.registry.iter().any(|tool| {
                    tool.name() == spec.name
                        && tool.effect == crate::registry::ToolEffect::GoalControl
                })
            });
        if !is_goal_control_only
            && !preview_template.tools.is_empty()
            && !preview_template
                .tools
                .iter()
                .any(|spec| spec.name == history_tool_name)
            && let Some(history_tool) = deps
                .registry
                .iter()
                .find(|tool| tool.name() == history_tool_name)
        {
            preview_template.tools.push(history_tool.spec.clone());
            preview_template.tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let request = assemble_context_request(
            &preview_template,
            &view,
            session,
            candidate_cp,
            &preview_refs,
            unavailable_attachment_ids,
            now_ms,
            plan.policy.history_context_tokens(),
        )?
        .request;
        if let Some(prepared) = deps.model.prepare_request(&request)? {
            prepared.require_fit()?;
        }
        Ok(())
    });
    if let Err(error) = candidate_check {
        let failure = if error.error_code
            == Some(desk_utils::error::DeskErrorCode::AI_CONTEXT_ITEM_TOO_LARGE.code())
        {
            FailureKind::InputTooLarge
        } else {
            FailureKind::StaleContext
        };
        let _ = report_context_compression_failure(
            deps.model,
            failure,
            Some(audit_context),
            Some(compression_usage),
        )
        .await;
        return Err(error);
    }
    let previous_state = session.model_context_state.clone();
    let previous_notices = session.context_notices.clone();
    let previous_observation = session.latest_model_context.clone();
    let previous_references = session.ui_references.clone();
    let previous_conversation = session.conversation.clone();
    let previous_disclosure = session.capability_disclosure.clone();
    let previous_thinking_prefix = session.thinking_prefix.clone();
    let covered_from = plan.covered_from_message_id.clone();
    let covered_through = plan.covered_through_message_id.clone();
    session.model_context_state = next_state;
    if let Err(error) = (|| -> Result<(), AgentError> {
        crate::conversation_attachment::model_read::settle_covered(
            &mut session.conversation,
            &covered_from,
            &covered_through,
        )?;
        session.prune_redundant_replay_dispositions();
        session
            .ui_references
            .register_message_ids(session.model_context_state.checkpoint_message_ids())?;
        session.ui_references.register_message_ids(
            session
                .model_context_state
                .checkpoint_boundary_message_ids(),
        )?;
        let active_cp = session
            .model_context_state
            .checkpoint_for_key(&view.policy_key);
        crate::work_state::observe_handoff_aliases(
            &mut session.ui_references,
            active_cp,
            &committed_omitted_anchors,
        )?;
        crate::work_state::observe_pending_event_aliases(
            &mut session.ui_references,
            &session.pending_model_events,
            &session.pending_auto_triggers,
        )?;
        session.capability_disclosure.compact_working_set(6);
        Ok(())
    })() {
        session.model_context_state = previous_state;
        session.ui_references = previous_references;
        session.conversation = previous_conversation;
        session.capability_disclosure = previous_disclosure;
        session.thinking_prefix = previous_thinking_prefix;
        return Err(error);
    }
    if let Some(observation) = &mut session.latest_model_context {
        observation.stale = true;
    }
    if let Some(basis) = &mut session.context_usage_basis {
        basis.clear_anchor();
    }
    session.record_context_notice(
        crate::model_context::ContextNotice::compacted(turn_id, generation, covered_message_count),
        (deps.clock)(),
    );
    // The host's conditional save decides every concurrent session change
    // (new input, takeover, a host write such as Manager grant revocation).
    // The caller classifies a newer input as superseded.
    if deps.session_seam.save(session).await.is_err() {
        session.model_context_state = previous_state;
        session.ui_references = previous_references;
        session.context_notices = previous_notices;
        session.latest_model_context = previous_observation;
        session.conversation = previous_conversation;
        session.capability_disclosure = previous_disclosure;
        session.thinking_prefix = previous_thinking_prefix;
        return Err(report_context_compression_failure(
            deps.model,
            FailureKind::StaleContext,
            Some(audit_context),
            Some(compression_usage),
        )
        .await);
    }
    deps.model.on_context_compression_succeeded(
        generation,
        summary_context_cost,
        final_context_cost,
    );
    deps.model
        .audit_context_compression(crate::seam::ContextCompressionAuditOutcome::Committed {
            context: audit_context,
            usage: compression_usage,
            summary_context_cost,
            final_context_cost,
        })
        .await;
    sink.on_context_compacted(turn_id, generation, covered_message_count);
    *pinned_context = planning_policy.clone();
    Ok(())
}
