//! Compare projected requests locally before summary generation. No model
//! calls, session mutations or budget reservations during this pass.
use super::*;
use crate::conversation_history::{
    LOAD_CONVERSATION_HISTORY_TOOL_NAME, MAX_HISTORY_BYTES_PER_FOCUS, MAX_HISTORY_LOOKUPS_PER_FOCUS,
};
use crate::model_context::{
    self, ContextBuildPlan, ContextProtectionSet, ModelContextState, PinnedContextPolicy,
    tool_history::{Candidates, reserve},
};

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
    history_calls: u32,
) -> Result<Option<ContextBuildPlan>, AgentError> {
    if template.result_locators.is_empty() {
        return Ok(None);
    }
    let history_tool = deps
        .registry
        .iter()
        .find(|t| t.name() == LOAD_CONVERSATION_HISTORY_TOOL_NAME && history_calls > 0);
    if history_tool.is_none()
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
    if history_tool.is_some() {
        model_context::ui_delta::select(&mut ready.view, template);
    }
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
        if let Some(history_tool) = history_tool
            && view.tools.needs_history()
            && !request
                .tools
                .iter()
                .any(|t| t.name == LOAD_CONVERSATION_HISTORY_TOOL_NAME)
        {
            request.tools.push(history_tool.spec.clone());
            request.tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(request)
    };
    let request = build(&ready.view)?;
    if history_tool.is_none()
        && !request.result_locators.iter().any(|l| {
            matches!(
                l.replay,
                model_context::tool_history::Replay::FileOverlap(_)
            )
        })
    {
        return Ok(None);
    }
    let Some(mut measured) = deps.model.prepare_request(&request)? else {
        return Ok(None);
    };
    let limit = measured.maximum_context_bytes;
    if measured.context_bytes <= limit {
        return Ok(Some(ContextBuildPlan::Ready(ready)));
    }
    if history_tool.is_none()
        || crate::thinking_context::thinking_chain_blocks_release(
            session,
            protection,
            policy
                .preserve_history
                .then_some(&policy.source_context_key),
        )
    {
        return Ok(None);
    }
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
            return Ok(None);
        }
    }
    if calls == 0 || available < 8192 {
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
        let Some(next) = deps.model.prepare_request(build(&ready.view)?.as_ref())? else {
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
    if let Some(next) = deps.model.prepare_request(build(&ready.view)?.as_ref())?
        && next.context_bytes <= limit.saturating_sub(slack)
    {
        return Ok(Some(ContextBuildPlan::Ready(ready)));
    }
    Ok(None)
}
