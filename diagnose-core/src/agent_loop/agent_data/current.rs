//! Fit optional current facts into an already selected required context view.
//! Durable source references are saved before a labelled body enters a request.

use super::*;
use crate::{
    ai_agent::{
        current_memory::{self, CurrentMemoryPayload},
        data_access::eligible_origin,
        data_control::CurrentMemoryUse,
        memory_access::usable_memory_scope,
        seam::{AgentDataReadUse, CurrentMemoryBlock},
    },
    native_ids::{self, Kind},
};
use desk_agent_protocol::ai_agent::memory::MemoryUsePurpose;

#[cfg(test)]
pub(in crate::agent_loop) async fn prepare(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    request: &mut ModelRequest,
    turn_id: &str,
) -> Result<usize, AgentError> {
    let (bytes, _) = prepare_with_prepared(deps, session, request, turn_id, None).await?;
    Ok(bytes)
}

pub(in crate::agent_loop) async fn prepare_with_prepared(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    request: &mut ModelRequest,
    turn_id: &str,
    baseline_hint: Option<crate::model_preparation::ModelRequestPreparation>,
) -> Result<
    (
        usize,
        Option<crate::model_preparation::ModelRequestPreparation>,
    ),
    AgentError,
> {
    let has_current_memory = request.messages.iter().any(current_memory::is_projection);
    let can_reuse_baseline = !has_current_memory && request.agent_data.is_none();
    let reusable_baseline = if can_reuse_baseline {
        baseline_hint
    } else {
        None
    };
    if request.use_case != crate::model_profile::ModelUseCase::Agent
        || request.compression_identity.is_some()
        || deps.model.command_completion_event_id().is_some()
        || !eligible_origin(session)
        || deps.session_seam.memory().is_none()
    {
        return Ok((0, reusable_baseline));
    }
    if request.context_conversation_id.as_deref() != Some(session.conversation_id.as_str()) {
        return Err(changed(
            "current memory preparation changed its original request",
        ));
    }
    let now = current_unix_ms(deps.clock)?;
    let access = fresh_access(deps, session, now).await?;
    if !access.settings.automatic_memory_enabled || usable_memory_scope(session, now).is_none() {
        if session
            .agent_data
            .as_ref()
            .is_some_and(|data| !data.current_memories.is_empty())
        {
            return Err(changed(
                "current memory references need source reconciliation",
            ));
        }
        request
            .messages
            .retain(|message| !current_memory::is_projection(message));
        request.preparation = None;
        request.agent_data = None;
        return Ok((0, reusable_baseline));
    }
    let mut base = Box::new(request.clone());
    base.messages
        .retain(|message| !current_memory::is_projection(message));
    base.preparation = None;
    base.agent_data = None;
    let baseline = match reusable_baseline {
        Some(prepared) => prepared,
        None => match request
            .timing
            .measure("memory_prepare", || deps.model.prepare_request(&base))?
        {
            Some(prepared) => prepared,
            None => {
                // An optional read cannot consume unmeasured provider context. The
                // original request keeps its existing projection and budget contracts.
                omit(deps, session, request, base).await?;
                return Ok((0, None));
            }
        },
    };
    baseline.require_fit()?;
    let available_tokens = baseline
        .maximum_input_tokens
        .saturating_sub(baseline.estimated_input_tokens);
    let summary_cap = session.agent_data.as_ref().map_or(usize::MAX, |data| {
        data.limits.memory.current_summary_bytes as usize
    });
    let mut maximum = crate::token_estimate::tokens_to_conservative_bytes(
        available_tokens.min(baseline.maximum_input_tokens / 2),
    )
    .min(summary_cap);
    if maximum == 0 {
        omit(deps, session, request, base).await?;
        return Ok((0, Some(baseline)));
    }
    let policy = deps
        .model
        .model_egress_policy()?
        .ok_or_else(|| changed("current memory requires an audited model destination"))?;
    // A wire mismatch gets one smaller preparation using the measured excess.
    // Both attempts stay within the original context budget and turn.
    for _ in 0..2 {
        let data = session
            .agent_data
            .as_ref()
            .ok_or_else(|| changed("current memory has no original agent state"))?;
        let preparation_id = native_ids::stable(
            Kind::AgentReadProjection,
            &(
                "automatic-current-memory-v2",
                &session.actor_id,
                &session.conversation_id,
                turn_id,
                session.input_revision,
                data.current_actor_input_seq,
                &data.retrieval_budget.episode_id,
                access.policy_revision,
                access.memory_state_generation,
                access.control_generation,
                &policy.destination,
                maximum,
            ),
        );
        let block = deps
            .session_seam
            .memory()
            .ok_or_else(|| changed("current memory storage disappeared"))?
            .current_memories(session, &policy.destination, &preparation_id, maximum, now)
            .await?;
        let projected = project(
            session,
            &access,
            block,
            maximum,
            current_unix_ms(deps.clock)?,
        )?;
        let Some(message) = &projected.message else {
            omit(deps, session, request, base).await?;
            return Ok((0, Some(baseline)));
        };
        let mut candidate = base.clone();
        let mut at = usize::from(
            candidate
                .messages
                .first()
                .is_some_and(|message| message.role == ChatRole::System),
        );
        while candidate.messages.get(at).is_some_and(|message| {
            crate::ai_agent::settings::is_personalization_projection(message)
                || crate::skills::is_projection(message)
        }) {
            at += 1;
        }
        candidate.messages.insert(at, message.clone());
        let after = request
            .timing
            .measure("memory_prepare", || deps.model.prepare_request(&candidate))?
            .ok_or_else(|| changed("current memory lost the exact model projection"))?;
        if after.maximum_input_tokens != baseline.maximum_input_tokens {
            return Err(changed(
                "current memory changed the pinned model context budget",
            ));
        }
        if after.estimated_input_tokens > after.maximum_input_tokens {
            let excess_tokens = after.estimated_input_tokens - after.maximum_input_tokens;
            let shrink_bytes = crate::token_estimate::tokens_to_conservative_bytes(excess_tokens);
            maximum = current_memory::framed_bytes(&message.text)
                .map_err(changed)?
                .saturating_sub(shrink_bytes);
            if maximum == 0 {
                break;
            }
            continue;
        }
        if !after.source_message_ids.contains(&message.message_id) {
            return Err(changed(
                "current memory was omitted from the actual model projection",
            ));
        }
        let references = prepare_uses(session, projected.uses)?;
        // Current summaries get record aliases in this save; request projection
        // only presents them and never allocates.
        let registered = session.ui_references.register_records(
            "memory_id",
            projected
                .memories
                .iter()
                .map(|memory| memory.memory_id.as_str()),
        )?;
        let data = session
            .agent_data
            .as_mut()
            .ok_or_else(|| changed("current memory lost its source session"))?;
        let dirty = registered
            || data.current_memories != projected.memories
            || data.read_uses != references;
        if dirty {
            data.current_memories = projected.memories;
            data.read_uses = references;
            // Candidate measurements are pure. Publish the body only after the
            // original source-reference CAS succeeds; no model call occurs here.
            let _save = request.timing.scope("save");
            deps.session_seam.save(session).await?;
        }
        let refs_same = request.ui_references.as_ref() == Some(&session.ui_references);
        *request = *candidate;
        // The request copied the alias table before these facts registered.
        if request.ui_references.is_some() {
            request.ui_references = Some(session.ui_references.clone());
        }
        let added = after
            .estimated_input_tokens
            .saturating_sub(baseline.estimated_input_tokens);
        let reusable_after = (!registered && refs_same).then_some(after);
        return Ok((added, reusable_after));
    }
    omit(deps, session, request, base).await?;
    Ok((0, Some(baseline)))
}

async fn omit(
    deps: &LoopDeps<'_>,
    session: &mut PersistedAgentSession,
    request: &mut ModelRequest,
    base: Box<ModelRequest>,
) -> Result<(), AgentError> {
    let data = session
        .agent_data
        .as_mut()
        .ok_or_else(|| changed("optional current memory lost its source session"))?;
    let had_memories = !data.current_memories.is_empty();
    let before_uses = data.read_uses.len();
    data.current_memories.clear();
    data.read_uses.retain(|old| {
        old.kind != crate::ai_agent::read_projection::ReadProjectionKind::CurrentMemories
    });
    if had_memories || data.read_uses.len() != before_uses {
        // Existing tool projections and producer dependencies survive. Omission is not
        // forgetting, source revocation or permission to relabel older output.
        let _save = request.timing.scope("save");
        deps.session_seam.save(session).await?;
    }
    *request = *base;
    Ok(())
}

struct ProjectedCurrent {
    message: Option<ChatMessage>,
    memories: Vec<CurrentMemoryUse>,
    uses: Vec<AgentDataReadUse>,
}

fn project(
    session: &PersistedAgentSession,
    access: &AgentDataToolAccess,
    block: CurrentMemoryBlock,
    maximum: usize,
    now: u64,
) -> Result<ProjectedCurrent, AgentError> {
    let data = session
        .agent_data
        .as_ref()
        .ok_or_else(|| changed("current memory has no source session"))?;
    if block.memory_state_generation != access.memory_state_generation
        || block.memory_state_generation != data.memory_state_generation
        || access.control_generation != data.control_generation
        || usable_memory_scope(session, now).is_none()
    {
        return Err(changed(
            "current memory changed its original generation or consent",
        ));
    }
    if block.summaries.is_empty() {
        return Ok(ProjectedCurrent {
            message: None,
            memories: Vec::new(),
            uses: Vec::new(),
        });
    }
    let content = CurrentMemoryPayload::new(
        block.memory_state_generation,
        block.has_more,
        block.summaries.clone(),
    )
    .encode(maximum, now)
    .map_err(changed)?
    .ok_or_else(|| changed("current memory exceeds its framed byte limit"))?;
    let usage = block
        .uses
        .into_iter()
        .next()
        .ok_or_else(|| changed("current memory source use is missing"))?;
    let envelope = block
        .source_envelopes
        .into_iter()
        .next()
        .ok_or_else(|| changed("current memory label is missing"))?;
    if usage
        .memories
        .iter()
        .any(|memory| memory.purpose != MemoryUsePurpose::SummaryIndex)
    {
        return Err(changed("current memory source use has wrong purpose"));
    }
    let summary_ids = block
        .summaries
        .iter()
        .map(|summary| summary.memory_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let usage_ids = usage
        .memories
        .iter()
        .map(|memory| memory.memory_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if summary_ids != usage_ids || summary_ids.len() != block.summaries.len() {
        return Err(changed("current memory summaries do not match source uses"));
    }
    let memories = usage.memories.clone();
    let mut message = ChatMessage::text(
        native_ids::stable(
            Kind::Message,
            &("current-memory-message-v1", &envelope.envelope_id),
        ),
        ChatRole::User,
        content,
    );
    message.turn_id = session.current_turn_id.clone();
    message.set_label(Some(envelope));
    Ok(ProjectedCurrent {
        message: Some(message),
        memories,
        uses: vec![usage],
    })
}

fn changed(message: &'static str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::Internal,
        message: message.into(),
        retryable: true,
        safe_for_model: false,
        error_code: Some(desk_utils::error::DeskErrorCode::AI_AGENT_DATA_CHANGED.code()),
    }
}

#[cfg(test)]
mod tests;

fn prepare_uses(
    session: &PersistedAgentSession,
    uses: Vec<AgentDataReadUse>,
) -> Result<Vec<crate::ai_agent::seam::AgentDataProjectionRef>, AgentError> {
    let data = session
        .agent_data
        .as_ref()
        .ok_or_else(|| invalid("missing agent data state"))?;
    let mut combined: Vec<_> = data
        .read_uses
        .iter()
        .filter(|old| {
            old.kind != crate::ai_agent::read_projection::ReadProjectionKind::CurrentMemories
        })
        .cloned()
        .collect();
    for usage in uses {
        let reference =
            usage.reference(crate::ai_agent::read_projection::ReadProjectionKind::CurrentMemories);
        if !combined.iter().any(|old| {
            old.projection_id == usage.projection_id
                && old.source_envelope_id == usage.source_envelope_id
        }) {
            combined.push(reference);
        }
    }
    Ok(combined)
}
