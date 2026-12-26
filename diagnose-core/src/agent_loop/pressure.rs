//! Compare projected requests locally before summary generation. No model
//! calls, session mutations or budget reservations during this pass.
use super::*;
use crate::conversation_history::{
    LOAD_CONVERSATION_HISTORY_TOOL_NAME, MAX_HISTORY_BYTES_PER_FOCUS, MAX_HISTORY_LOOKUPS_PER_FOCUS,
};
use crate::model_context::{
    self, ContextBuildPlan, ContextProtectionSet, ModelContextState, PinnedContextPolicy,
    tool_history::{Candidates, Replay, UiReceiptReason, reserve},
};

pub(super) fn sync_projection(
    request: &mut ModelRequest,
    registry: &[RegisteredTool],
    view: &model_context::ModelContextView,
    can_load: bool,
) {
    let exposed = view.tools.needs_history()
        || view
            .messages
            .iter()
            .any(|m| m.role == ChatRole::ContextSummary);
    phases::sync_history_spec(request, registry, exposed && can_load);
}

fn quota(session: &crate::session::PersistedAgentSession, history_calls: u32) -> (usize, usize) {
    let mut calls = MAX_HISTORY_LOOKUPS_PER_FOCUS
        .saturating_sub(session.focus_epoch.history_lookup_calls) as usize;
    calls = calls.min(history_calls as usize);
    let mut available = MAX_HISTORY_BYTES_PER_FOCUS
        .saturating_sub(session.focus_epoch.history_result_bytes) as usize;
    if session.uses_owner_agent_data()
        && let Some(data) = &session.agent_data
    {
        let budget = &data.retrieval_budget;
        available =
            available.min(budget.limits.read_bytes.saturating_sub(budget.read_bytes) as usize);
        calls = calls.min(budget.limits.read_calls.saturating_sub(budget.read_calls) as usize);
        if budget.limits.response_bytes < 8192 {
            return (0, 0);
        }
    }
    (calls, available)
}

pub(super) struct PreparedFit {
    pub plan: ContextBuildPlan,
    pub assembled: Option<AssembledContextRequest>,
    pub preparation: Option<crate::model_preparation::ModelRequestPreparation>,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn try_fit(
    deps: &LoopDeps<'_>,
    session: &crate::session::PersistedAgentSession,
    state: &ModelContextState,
    policy: &PinnedContextPolicy,
    template: &ModelRequest,
    protection: &ContextProtectionSet,
    unavailable: &std::collections::BTreeSet<String>,
    history_calls: Option<u32>,
) -> Result<Option<ContextBuildPlan>, AgentError> {
    Ok(try_fit_with_prepared(
        deps,
        session,
        state,
        policy,
        template,
        protection,
        unavailable,
        history_calls,
    )?
    .map(|fit| fit.plan))
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn try_fit_with_prepared(
    deps: &LoopDeps<'_>,
    session: &crate::session::PersistedAgentSession,
    state: &ModelContextState,
    policy: &PinnedContextPolicy,
    template: &ModelRequest,
    protection: &ContextProtectionSet,
    unavailable: &std::collections::BTreeSet<String>,
    history_calls: Option<u32>,
) -> Result<Option<PreparedFit>, AgentError> {
    if template.result_locators.is_empty() {
        return Ok(None);
    }
    let (calls, available) = quota(session, history_calls.unwrap_or(0));
    let can_shorten = calls > 0
        && available >= 8192
        && deps
            .registry
            .iter()
            .any(|t| t.name() == LOAD_CONVERSATION_HISTORY_TOOL_NAME)
        && !crate::thinking_context::thinking_chain_blocks_release(
            session,
            protection,
            policy
                .preserve_history
                .then_some(&policy.source_context_key),
        );
    let has_ui = session
        .conversation
        .iter()
        .any(|m| model_context::tool_history::name(m) == Some("inspect_desktop_ui"));
    let has_file = session
        .conversation
        .iter()
        .any(|m| model_context::tool_history::name(m) == Some("read_text_file"));
    let has_exec = can_shorten
        && session
            .conversation
            .iter()
            .any(|m| model_context::tool_history::name(m) == Some("exec_command"));
    let has_file_or_exec = (can_shorten && has_file) || has_exec;
    if !can_shorten
        && !has_ui
        && !template
            .result_locators
            .iter()
            .any(|l| l.text_read.is_some())
    {
        return Ok(None);
    }
    let Ok(ContextBuildPlan::Ready(mut ready)) = model_context::replay_plan(
        &session.model_conversation(),
        state,
        policy,
        session.version,
        deps.model.context_planning_options(),
    ) else {
        return Ok(None);
    };
    let had_history_tool = ready.view.tools.needs_history()
        || ready
            .view
            .messages
            .iter()
            .any(|m| m.role == ChatRole::ContextSummary);
    let mut replacements: Vec<model_context::file_latest::ActiveReplacement> = if has_ui {
        model_context::ui_latest::select(
            &mut ready.view,
            template,
            policy,
            protection,
            &session.ui_references,
            can_shorten,
        )
        .into_iter()
        .map(|change| model_context::file_latest::ActiveReplacement {
            old: change.old,
            successor: change.successor,
            expanded: change.expanded,
            original: change.original,
            next: Replay::UiReceipt(change.reason),
        })
        .collect()
    } else {
        Vec::new()
    };
    if has_file_or_exec {
        replacements.extend(model_context::file_latest::select(
            &mut ready.view,
            template,
            policy,
            protection,
            &session.ui_references,
            can_shorten,
        ));
        replacements.extend(model_context::exec_latest::select(
            &mut ready.view,
            template,
            policy,
            protection,
            &session.ui_references,
            can_shorten,
        ));
    }
    let introduced_history_tool = !had_history_tool && ready.view.tools.needs_history();
    if introduced_history_tool {
        for change in &mut replacements {
            change.expanded = true;
        }
    }
    let checkpoint = ready.next_state.checkpoint_for_key(&ready.view.policy_key);
    let now = if session.surface == crate::session::AgentSessionSurface::AiAgent {
        current_unix_ms(deps.clock)?
    } else {
        0
    };
    let build =
        |view: &model_context::ModelContextView| -> Result<AssembledContextRequest, AgentError> {
            let mut assembled = assemble_context_request(
                template,
                view,
                session,
                checkpoint,
                &session.ui_references,
                unavailable,
                now,
                policy.history_context_tokens(),
            )?;
            sync_projection(
                &mut assembled.request,
                deps.registry,
                view,
                history_calls.is_some(),
            );
            Ok(assembled)
        };
    let mut assembled = build(&ready.view)?;
    if !can_shorten
        && !has_ui
        && !has_file_or_exec
        && !assembled.request.result_locators.iter().any(|l| {
            matches!(
                l.replay,
                model_context::tool_history::Replay::FileOverlap(_)
            )
        })
    {
        return Ok(None);
    }
    let measure = |candidate: &crate::seam::ModelRequest| {
        template
            .timing
            .measure("candidate", || deps.model.prepare_request(candidate))
    };
    let Some(mut measured) = measure(&assembled.request)? else {
        return Ok(None);
    };
    // Prove that a usable successor reached this projection, not just a locator.
    if !replacements.is_empty() {
        let projected = crate::ui_model_ids::project_request(&assembled.request);
        let projected_by_id: std::collections::HashMap<&str, &crate::chat::ChatMessage> = projected
            .messages
            .iter()
            .map(|m| (m.message_id.as_str(), m))
            .collect();
        let projected_replay: std::collections::HashMap<&str, &Replay> = projected
            .result_locators
            .iter()
            .map(|l| (l.message_id.as_str(), &l.replay))
            .collect();
        let mut restored = false;
        for change in &mut replacements {
            let shown = projected_by_id.get(change.successor.as_str()).copied();
            let replay_ok = projected_replay
                .get(change.successor.as_str())
                .is_some_and(|r| {
                    matches!(
                        r,
                        Replay::Full | Replay::Observation | Replay::FileOverlap(_)
                    )
                });
            let is_ui = matches!(change.next, Replay::UiReceipt(_));
            let ui_text_ok = !is_ui
                || shown.is_some_and(|message| {
                    message.text.lines().last() != Some(crate::ui_model_tree::UNAVAILABLE)
                });
            let current = &mut ready.view.tools.active.get_mut(&change.old).unwrap().replay;
            if let Some(message) = shown
                && measured.source_message_ids.contains(&change.successor)
                && replay_ok
                && ui_text_ok
            {
                if matches!(change.next, Replay::UiReceipt(UiReceiptReason::Superseded))
                    && crate::ui_model_tree::display_truncated(&message.text)
                {
                    // A shorter rendering proves a new query, not complete coverage.
                    change.next = Replay::UiReceipt(UiReceiptReason::RootRequeried);
                    change.expanded = true;
                    *current = change.next.clone();
                    restored = true;
                }
            } else {
                *current = change.original.clone();
                restored = true;
            }
        }
        if restored {
            assembled = build(&ready.view)?;
            let Some(next) = measure(&assembled.request)? else {
                return Ok(None);
            };
            measured = next;
        }
    }
    // Compare actual wire forms including the cost of enabling history access.
    let expanded = replacements
        .iter()
        .filter(|change| {
            change.expanded
                && matches!(
                    ready.view.tools.active[&change.old].replay,
                    Replay::UiReceipt(_) | Replay::Superseded(_)
                )
        })
        .collect::<Vec<_>>();
    if !expanded.is_empty() {
        for change in &expanded {
            ready.view.tools.active.get_mut(&change.old).unwrap().replay = change.original.clone();
        }
        let baseline = build(&ready.view)?;
        let Some(full) = measure(&baseline.request)? else {
            return Ok(None);
        };
        if full.estimated_input_tokens <= measured.estimated_input_tokens {
            assembled = baseline;
            measured = full;
        } else {
            for change in expanded {
                ready.view.tools.active.get_mut(&change.old).unwrap().replay = change.next.clone();
            }
        }
    }
    // Clear any `FileOverlap` reference pointing at a base that settled as
    // superseded/omitted after delivery checks and baseline rollbacks.
    if model_context::tool_history::clear_retired_overlap_bases(&mut ready.view.tools.active) {
        assembled = build(&ready.view)?;
        let Some(next) = measure(&assembled.request)? else {
            return Ok(None);
        };
        measured = next;
    }
    let permille = session
        .context_usage_basis
        .as_ref()
        .map_or(crate::token_estimate::DEFAULT_CALIBRATION_PERMILLE, |b| {
            b.calibration_permille()
        });
    let limit = policy.effective_input_limit_tokens();
    let est_tokens = |p: &crate::model_preparation::ModelRequestPreparation| -> usize {
        crate::token_estimate::apply_calibration(p.estimated_input_tokens, permille)
    };
    if est_tokens(&measured) <= limit && measured.total_bytes <= measured.max_wire_bytes {
        return Ok(Some(PreparedFit {
            plan: ContextBuildPlan::Ready(ready),
            assembled: Some(assembled),
            preparation: Some(measured),
        }));
    }
    if !can_shorten {
        return Ok(None);
    }
    let Some(candidates) = Candidates::collect(
        &ready.view,
        &session.ui_references,
        &assembled.request,
        policy,
        protection,
        &session.native_context_protection_set(),
    ) else {
        return Ok(None);
    };
    let history = &mut ready.view.tools;
    let target = limit.saturating_sub(reserve(&history.growth, policy.history_context_tokens()));
    let (changed, more) = candidates.shorten(history, est_tokens(&measured).saturating_sub(target));
    if changed > 0 {
        assembled = build(&ready.view)?;
        let Some(next) = measure(&assembled.request)? else {
            return Ok(None);
        };
        measured = next;
        if est_tokens(&measured) <= limit && measured.total_bytes <= measured.max_wire_bytes {
            return Ok(Some(PreparedFit {
                plan: ContextBuildPlan::Ready(ready),
                assembled: Some(assembled),
                preparation: Some(measured),
            }));
        }
    }
    let slack = if more {
        candidates.shorten(&mut ready.view.tools, usize::MAX);
        model_context::tool_history::clear_retired_overlap_bases(&mut ready.view.tools.active);
        0
    } else {
        let slack = 3_072;
        if !candidates.partial(
            &mut ready.view.tools,
            calls,
            available,
            est_tokens(&measured)
                .saturating_sub(limit)
                .saturating_add(slack),
        ) {
            return Ok(None);
        }
        model_context::tool_history::clear_retired_overlap_bases(&mut ready.view.tools.active);
        slack
    };
    assembled = build(&ready.view)?;
    if let Some(next) = measure(&assembled.request)?
        && est_tokens(&next) <= limit.saturating_sub(slack)
        && next.total_bytes <= next.max_wire_bytes
    {
        return Ok(Some(PreparedFit {
            plan: ContextBuildPlan::Ready(ready),
            assembled: Some(assembled),
            preparation: Some(next),
        }));
    }
    Ok(None)
}
