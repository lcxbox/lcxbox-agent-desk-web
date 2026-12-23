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
    let mut replacements = if has_ui {
        model_context::ui_latest::select(
            &mut ready.view,
            template,
            policy,
            protection,
            &session.ui_references,
            can_shorten,
        )
    } else {
        Vec::new()
    };
    let checkpoint = ready.next_state.checkpoint_for_key(&ready.view.policy_key);
    let now = if session.surface == crate::session::AgentSessionSurface::AiAgent {
        current_unix_ms(deps.clock)?
    } else {
        0
    };
    let build = |view: &model_context::ModelContextView| -> Result<Box<ModelRequest>, AgentError> {
        let mut request = assemble_context_request(
            template,
            view,
            session,
            checkpoint,
            &session.ui_references,
            unavailable,
            now,
            policy.history_context_bytes(),
        )?
        .request;
        sync_projection(&mut request, deps.registry, view, history_calls.is_some());
        Ok(request)
    };
    let mut request = build(&ready.view)?;
    if !can_shorten
        && !has_ui
        && !request.result_locators.iter().any(|l| {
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
    let Some(mut measured) = measure(&request)? else {
        return Ok(None);
    };
    // Prove that a usable tree reached this projection, not just a locator.
    if !replacements.is_empty() {
        let projected = crate::ui_model_ids::project_request(&request);
        let mut restored = false;
        for change in &mut replacements {
            let shown = projected
                .messages
                .iter()
                .find(|m| m.message_id == change.successor);
            let current = &mut ready.view.tools.active.get_mut(&change.old).unwrap().replay;
            if let Some(message) = shown
                && measured.source_message_ids.contains(&change.successor)
                && projected.result_locators.iter().any(|l| {
                    l.message_id == change.successor
                        && matches!(l.replay, Replay::Full | Replay::Observation)
                })
                && message.text.lines().last() != Some(crate::ui_model_tree::UNAVAILABLE)
            {
                if change.reason == UiReceiptReason::Superseded
                    && crate::ui_model_tree::display_truncated(&message.text)
                {
                    // A shorter rendering proves a new query, not complete coverage.
                    change.reason = UiReceiptReason::RootRequeried;
                    change.expanded = true;
                    *current = Replay::UiReceipt(change.reason);
                    restored = true;
                }
            } else {
                *current = change.original.clone();
                restored = true;
            }
        }
        if restored {
            request = build(&ready.view)?;
            let Some(next) = measure(&request)? else {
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
                    model_context::tool_history::Replay::UiReceipt(_)
                )
        })
        .collect::<Vec<_>>();
    if !expanded.is_empty() {
        for change in &expanded {
            ready.view.tools.active.get_mut(&change.old).unwrap().replay = change.original.clone();
        }
        let baseline = build(&ready.view)?;
        let Some(full) = measure(&baseline)? else {
            return Ok(None);
        };
        if full.context_bytes <= measured.context_bytes {
            request = baseline;
            measured = full;
        } else {
            for change in expanded {
                ready.view.tools.active.get_mut(&change.old).unwrap().replay =
                    Replay::UiReceipt(change.reason);
            }
        }
    }
    let limit = measured.maximum_context_bytes;
    if measured.context_bytes <= limit {
        return Ok(Some(ContextBuildPlan::Ready(ready)));
    }
    if !can_shorten {
        return Ok(None);
    }
    let Some(candidates) = Candidates::collect(
        &ready.view,
        &session.ui_references,
        &request,
        policy,
        protection,
        &session.native_context_protection_set(),
    ) else {
        return Ok(None);
    };
    let history = &mut ready.view.tools;
    let target = limit.saturating_sub(reserve(&history.growth, policy.history_context_bytes()));
    let (changed, more) =
        candidates.shorten(history, measured.context_bytes.saturating_sub(target));
    if changed > 0 {
        let Some(next) = measure(build(&ready.view)?.as_ref())? else {
            return Ok(None);
        };
        measured = next;
        if measured.context_bytes <= limit {
            return Ok(Some(ContextBuildPlan::Ready(ready)));
        }
    }
    let slack = if more {
        candidates.shorten(&mut ready.view.tools, usize::MAX);
        0
    } else {
        let slack = 12288;
        if !candidates.partial(
            &mut ready.view.tools,
            calls,
            available,
            measured
                .context_bytes
                .saturating_sub(limit)
                .saturating_add(slack),
        ) {
            return Ok(None);
        }
        slack
    };
    if let Some(next) = measure(build(&ready.view)?.as_ref())?
        && next.context_bytes <= limit.saturating_sub(slack)
    {
        return Ok(Some(ContextBuildPlan::Ready(ready)));
    }
    Ok(None)
}
