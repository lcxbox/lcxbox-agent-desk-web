//! Authorization for compression is checked against the original messages,
//! not inferred from their redacted or summarized representation.

use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet, HashSet},
};

#[cfg(test)]
thread_local! {
    static EXPORT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SOURCE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use desk_agent_protocol::data_lineage::{ContentRef, DataEnvelope};

use super::*;
use crate::{
    chat::ModelTurn,
    data_policy::{ConservativeDerivation, derive_conservatively},
    model_egress::{ModelEgressPolicy, model_turn_content_bytes},
    prompt::ResponseFormatSpec,
    seam::ModelRequest,
};

// Reserve one lineage slot for a prior checkpoint's own model-output envelope.
pub(super) const MAX_SUMMARY_SOURCES: usize =
    desk_agent_protocol::data_lineage::MAX_LINEAGE_ITEMS - 1;

/// Reconcile the model-only floor before freezing compression sources. Never
/// delete transcript data or extend a source's authority/retention boundary.
pub fn reconcile_context_eligibility(
    egress: &ModelEgressPolicy,
    conversation: &[ChatMessage],
    state: &ModelContextState,
    policy: &PinnedContextPolicy,
    protection: &ContextProtectionSet,
    version: i64,
) -> Result<Option<FloorReconciliationPlan>, ModelContextError> {
    if conversation.is_empty() {
        return Ok(None);
    }
    let groups = group_messages_for_policy(conversation, policy)?;
    let protected = protected_group_indices(conversation, &groups, protection)?;
    let key = policy.key();
    let entry = state.entries.iter().find(|entry| entry.policy_key == key);
    let floor = resolve_floor(conversation, &groups, entry)?;
    let retained = egress.retained_history_ids(conversation);
    // A restriction-only floor is not a capacity checkpoint. Reconsider it when
    // every original group is authorized again; normal planning below still
    // enforces the byte budget and performs compression when required.
    if floor > 0
        && entry.is_some_and(|entry| entry.checkpoint.is_none())
        && groups.iter().all(|group| group.replay_safe)
        && conversation
            .iter()
            .all(|message| retained.contains(&message.message_id))
    {
        let mut next_state = state.clone();
        let next = next_state
            .entries
            .iter_mut()
            .find(|entry| entry.policy_key == key)
            .unwrap();
        next.floor_group_head_message_id = None;
        next.floor_after_group_head_message_id = None;
        next.last_used_session_version = version;
        return Ok(Some(FloorReconciliationPlan {
            notice_kind: ContextNoticeKind::Refreshed,
            base_state: state.clone(),
            next_state,
            discarded_through_message_id: conversation[groups[floor - 1].end - 1]
                .message_id
                .clone(),
        }));
    }

    let current_turn = conversation
        .iter()
        .rev()
        .find_map(|message| message.turn_id.as_ref());
    let last_invalid = groups
        .iter()
        .enumerate()
        .skip(floor)
        .filter_map(|(index, group)| {
            let ineligible = conversation[group.start..group.end]
                .iter()
                .any(|message| !retained.contains(&message.message_id));
            ineligible.then_some(index)
        })
        .max();
    if let Some(last) = last_invalid {
        if protected.range(..=last).next().is_some()
            || conversation[..groups[last].end]
                .iter()
                .any(|message| current_turn.is_some() && message.turn_id.as_ref() == current_turn)
        {
            return Err(ModelContextError::InvalidProtectionReference(
                conversation[groups[last].start].message_id.clone(),
            ));
        }
        return floor_reconciliation_plan(
            conversation,
            state,
            policy,
            version,
            &groups,
            last + 1,
            None,
        )
        .map(|mut plan| {
            plan.notice_kind = ContextNoticeKind::Restricted;
            Some(plan)
        });
    }
    if entry.and_then(|entry| entry.checkpoint.as_ref()).is_some()
        && authorize_context_checkpoint(egress, state, &key, conversation).is_err()
    {
        if policy.preserve_history {
            return Err(lineage_error());
        }
        // A checkpoint summarizes only groups before its floor. Keep that
        // monotonic floor when dropping a summary that may no longer be sent.
        if floor == 0 {
            return Err(ModelContextError::StaleCompressionPlan);
        }
        return floor_reconciliation_plan(
            conversation,
            state,
            policy,
            version,
            &groups,
            floor,
            None,
        )
        .map(|mut plan| {
            plan.notice_kind = ContextNoticeKind::Restricted;
            Some(plan)
        });
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSummarySourceV1 {
    pub message_id: String,
    /// Label of the canonical message; a rewritten body always carries a new
    /// label, so the id binds the summarized body.
    pub envelope_id: String,
    /// Completion status is set after persistence and is visible to the model.
    pub tool_ok: Option<bool>,
}

fn source_binding(
    message_id: &str,
    message: &ChatMessage,
) -> Result<ContextSummarySourceV1, ModelContextError> {
    let canonical = canonical_stored_message(message).map_err(|_| lineage_error())?;
    if canonical.safety_review_status == Some(crate::chat::MessageSafetyReviewStatus::Pending) {
        return Err(lineage_error());
    }
    // An unlabeled body could change without changing its binding.
    let envelope_id = canonical
        .data_envelope
        .as_ref()
        .map(|label| label.envelope_id.clone())
        .ok_or_else(lineage_error)?;
    Ok(ContextSummarySourceV1 {
        message_id: message_id.into(),
        envelope_id,
        tool_ok: canonical.tool_ok,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSummaryDerivationV1 {
    pub export_authorization_id: String,
    pub compressor: CompressorProvenanceV1,
    pub generation: u32,
    pub model_output_envelope_id: String,
    pub model_output_digest_sha256: String,
    pub compression_input_envelope_id: String,
    pub summary_envelope_id: String,
    pub sources: Vec<ContextSummarySourceV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSummaryLineageV1 {
    pub envelope: DataEnvelope,
    /// Includes continuation-lens dependencies, not just cited/covered history.
    pub sources: Vec<ContextSummarySourceV1>,
    /// Earliest expiration among any `ReusableProviderResults` sources across
    /// derivations; checked under `permission_resume` without rescanning old generations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reusable_results_expires_at_unix_ms: Option<u64>,
    /// Lightweight receipt index per generation (no duplicated full DataEnvelopes).
    pub derivations: Vec<ContextSummaryDerivationV1>,
}

pub struct AuthorizedCompressionInput {
    pub messages: Vec<ChatMessage>,
    sources: Vec<ContextSummarySourceV1>,
    reusable_results_expires_at_unix_ms: Option<u64>,
    prior_derivations: Vec<ContextSummaryDerivationV1>,
    generation: u32,
}

/// Recheck a persisted checkpoint without reminting its export authority or TTL.
/// Missing legacy labels are accepted only by non-strict model seams.
pub fn authorize_context_checkpoint(
    policy: &ModelEgressPolicy,
    state: &ModelContextState,
    key: &ContextPolicyKey,
    conversation: &[ChatMessage],
) -> Result<(), ModelContextError> {
    authorize_checkpoint(
        policy,
        state,
        key,
        conversation,
        0,
        conversation.len(),
        &OnceCell::new(),
    )
}

/// Cold-archive-aware variant of [`authorize_context_checkpoint`].
pub fn authorize_context_checkpoint_with_archive(
    policy: &ModelEgressPolicy,
    state: &ModelContextState,
    key: &ContextPolicyKey,
    conversation: &[ChatMessage],
    archived_message_count: usize,
    through_end: usize,
) -> Result<(), ModelContextError> {
    authorize_checkpoint(
        policy,
        state,
        key,
        conversation,
        archived_message_count,
        through_end,
        &OnceCell::new(),
    )
}

fn authorize_checkpoint(
    policy: &ModelEgressPolicy,
    state: &ModelContextState,
    key: &ContextPolicyKey,
    conversation: &[ChatMessage],
    archived_message_count: usize,
    through_end: usize,
    _history_exports: &OnceCell<HashSet<String>>,
) -> Result<(), ModelContextError> {
    let Some(checkpoint) = state
        .entries
        .iter()
        .find(|entry| &entry.policy_key == key)
        .and_then(|entry| entry.checkpoint.as_ref())
    else {
        return Ok(());
    };
    let checkpoint = checkpoint.v1();
    let lineage = checkpoint.lineage.as_ref().ok_or_else(lineage_error)?;
    let canonical = canonical_json(&checkpoint.summary)?;
    validate_summary_lineage_with_archive(
        lineage,
        &canonical,
        conversation,
        archived_message_count,
        through_end,
    )?;
    if lineage.derivations.last().is_none_or(|step| {
        step.compressor != checkpoint.compressor
            || step.generation != checkpoint.generation
            || step.summary_envelope_id != lineage.envelope.envelope_id
    }) {
        return Err(lineage_error());
    }
    if policy.permission_resume
        && let Some(expires_at) = lineage.reusable_results_expires_at_unix_ms
        && expires_at
            <= policy
                .now_unix_ms
                .saturating_add(crate::model_egress::MODEL_CALL_RETENTION_HEADROOM_MS)
    {
        return Err(lineage_error());
    }
    authorize_bytes(policy, &lineage.envelope, canonical.as_bytes())?;
    Ok(())
}

/// Authorize every source of a compression plan computed in this process for
/// the model destination. Unlike a normal history request, none of its required
/// inputs may be silently pruned: that would leave the citation range
/// inconsistent with the summary.
pub fn authorize_compression_input(
    policy: &ModelEgressPolicy,
    plan: &CompressionPlan,
    conversation: &[ChatMessage],
) -> Result<AuthorizedCompressionInput, ModelContextError> {
    let history_exports = OnceCell::new();
    authorize_checkpoint(
        policy,
        &plan.base_state,
        &plan.policy_key,
        conversation,
        plan.archived_message_count,
        conversation.len(),
        &history_exports,
    )?;
    let sources = compression_source_bindings(plan, conversation)?;
    let mut reusable_results_expires_at_unix_ms = prior_checkpoint(plan)
        .and_then(|checkpoint| checkpoint.lineage.as_ref())
        .and_then(|lineage| lineage.reusable_results_expires_at_unix_ms);
    let mut parents = authorize_sources(policy, &sources, conversation, &history_exports)?;
    for parent in &parents {
        if parent.provenance.source_tool_name
            == crate::model_message_labels::ServerResultSource::ReusableProviderResults.as_str()
            && let Some(expiry) = parent
                .retention
                .expires_at_unix_ms
                .or(match parent.content {
                    ContentRef::EphemeralObservation {
                        expires_at_unix_ms, ..
                    } => Some(expires_at_unix_ms),
                    _ => None,
                })
        {
            reusable_results_expires_at_unix_ms = Some(
                reusable_results_expires_at_unix_ms.map_or(expiry, |current| current.min(expiry)),
            );
        }
    }
    if let Some(checkpoint) = prior_checkpoint(plan) {
        let lineage = checkpoint.lineage.as_ref().ok_or_else(lineage_error)?;
        parents.push(authorize_bytes(
            policy,
            &lineage.envelope,
            canonical_json(&checkpoint.summary)?.as_bytes(),
        )?);
    }
    let mut messages = compression_request_messages(plan);
    let packed = messages.last_mut().ok_or_else(lineage_error)?;
    packed.set_label(Some(derive_projection(
        &packed.text,
        &parents,
        "compression-input",
        plan.generation,
    )?));
    authorize_bytes(
        policy,
        packed.data_envelope.as_ref().ok_or_else(lineage_error)?,
        packed.text.as_bytes(),
    )?;
    Ok(AuthorizedCompressionInput {
        messages,
        sources,
        reusable_results_expires_at_unix_ms,
        generation: plan.generation,
        prior_derivations: prior_checkpoint(plan)
            .and_then(|checkpoint| checkpoint.lineage.as_ref())
            .map_or_else(Vec::new, |lineage| lineage.derivations.clone()),
    })
}

/// Canonicalization and deterministic omitted-evidence annotations derive from
/// the accepted provider output. They never become a fresh user export grant.
pub fn bind_context_summary_lineage(
    policy: &ModelEgressPolicy,
    validated: &mut ValidatedContextSummary,
    turn: &ModelTurn,
    input: &AuthorizedCompressionInput,
) -> Result<(), ModelContextError> {
    let output = turn
        .provider_meta
        .data_envelope
        .as_ref()
        .ok_or_else(lineage_error)?;
    let bytes = model_turn_content_bytes(turn).map_err(|_| lineage_error())?;
    authorize_bytes(policy, output, &bytes)?;
    let packed = input
        .messages
        .last()
        .and_then(|message| message.data_envelope.as_ref())
        .ok_or_else(lineage_error)?;
    let canonical = canonical_json(&validated.summary)?;
    let mut envelope = derive_projection(
        &canonical,
        &[output.clone(), packed.clone()],
        crate::model_message_labels::sources::CHECKPOINT_SUMMARY,
        0,
    )?;
    envelope.provenance.source_object_id = Some(source_binding_digest(&envelope, &input.sources)?);
    authorize_bytes(policy, &envelope, canonical.as_bytes())?;
    let mut derivations = input.prior_derivations.clone();
    derivations.push(ContextSummaryDerivationV1 {
        export_authorization_id: policy.export_authorization_id.clone(),
        compressor: validated.compressor.clone(),
        generation: input.generation,
        model_output_envelope_id: output.envelope_id.clone(),
        model_output_digest_sha256: output
            .content_sha256()
            .ok_or_else(lineage_error)?
            .to_owned(),
        compression_input_envelope_id: packed.envelope_id.clone(),
        summary_envelope_id: envelope.envelope_id.clone(),
        sources: input.sources.clone(),
    });
    validated.lineage = Some(ContextSummaryLineageV1 {
        envelope,
        sources: input.sources.clone(),
        reusable_results_expires_at_unix_ms: input.reusable_results_expires_at_unix_ms,
        derivations,
    });
    Ok(())
}

pub(super) fn compression_source_bindings(
    plan: &CompressionPlan,
    conversation: &[ChatMessage],
) -> Result<Vec<ContextSummarySourceV1>, ModelContextError> {
    // Bind only this generation's actual summary inputs; earlier generations are
    // carried through `derivations[*].sources` and the prior summary envelope.
    let ids = plan
        .input
        .summarize_prefix
        .iter()
        .map(|message| message.message_id.as_str())
        .collect::<BTreeSet<_>>();
    if let Some(checkpoint) = prior_checkpoint(plan) {
        let lineage = checkpoint.lineage.as_ref().ok_or_else(lineage_error)?;
        for step in &lineage.derivations {
            validate_source_bindings_with_archive(
                &step.sources,
                conversation,
                plan.archived_message_count,
                conversation.len(),
            )?;
        }
    }
    if ids.is_empty() || ids.len() > MAX_SUMMARY_SOURCES {
        return Err(lineage_error());
    }
    let messages = conversation_index(conversation)?;
    ids.into_iter()
        .map(|id| {
            let message = messages.get(id).ok_or_else(lineage_error)?;
            source_binding(id, message)
        })
        .collect()
}

fn prior_checkpoint(plan: &CompressionPlan) -> Option<&ContextCheckpointV1> {
    plan.base_state
        .entries
        .iter()
        .find(|entry| entry.policy_key == plan.policy_key)
        .and_then(|entry| entry.checkpoint.as_ref())
        .map(ContextCheckpoint::v1)
}

fn conversation_index(
    conversation: &[ChatMessage],
) -> Result<BTreeMap<&str, &ChatMessage>, ModelContextError> {
    let messages = conversation
        .iter()
        .map(|message| (message.message_id.as_str(), message))
        .collect::<BTreeMap<_, _>>();
    if messages.len() != conversation.len() {
        return Err(lineage_error());
    }
    Ok(messages)
}

fn validate_source_bindings(
    sources: &[ContextSummarySourceV1],
    conversation: &[ChatMessage],
) -> Result<(), ModelContextError> {
    validate_source_bindings_with_archive(sources, conversation, 0, conversation.len())
}

fn validate_source_bindings_with_archive(
    sources: &[ContextSummarySourceV1],
    conversation: &[ChatMessage],
    archived_message_count: usize,
    through_end: usize,
) -> Result<(), ModelContextError> {
    if sources.is_empty() || sources.len() > MAX_SUMMARY_SOURCES {
        return Err(lineage_error());
    }
    let messages = conversation_index(conversation)?;
    let covered_end = through_end.min(conversation.len());
    let covered_ids = (archived_message_count > 0).then(|| {
        conversation[..covered_end]
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<HashSet<_>>()
    });
    let mut previous: Option<&str> = None;
    for source in sources {
        if previous.is_some_and(|id| id >= source.message_id.as_str()) {
            return Err(lineage_error());
        }
        match messages.get(source.message_id.as_str()) {
            Some(message) => {
                if let Some(covered) = &covered_ids
                    && !covered.contains(source.message_id.as_str())
                {
                    return Err(lineage_error());
                }
                if source_binding(&source.message_id, message)? != *source {
                    return Err(lineage_error());
                }
            }
            None if archived_message_count > 0 => {
                // Archived source IDs are bound by `source_binding_digest` +
                // `lineage.envelope` + DB receipt audit; hot suffix IDs are
                // rejected above.
                if source.message_id.is_empty() || source.message_id.len() > MAX_SOURCE_ID_BYTES {
                    return Err(lineage_error());
                }
            }
            None => return Err(lineage_error()),
        }
        previous = Some(&source.message_id);
    }
    Ok(())
}

pub(super) fn validate_summary_lineage_with_archive(
    lineage: &ContextSummaryLineageV1,
    canonical: &str,
    conversation: &[ChatMessage],
    archived_message_count: usize,
    through_end: usize,
) -> Result<(), ModelContextError> {
    validate_source_bindings_with_archive(
        &lineage.sources,
        conversation,
        archived_message_count,
        through_end,
    )?;
    validate_summary_derivations_with_archive(
        lineage,
        conversation,
        archived_message_count,
        through_end,
    )?;
    lineage.envelope.validate().map_err(|_| lineage_error())?;
    if lineage.envelope.provenance.source_object_id.as_deref()
        != Some(source_binding_digest(&lineage.envelope, &lineage.sources)?.as_str())
        || !matches!(&lineage.envelope.content, ContentRef::ImmutableBlob { size_bytes, .. }
            if *size_bytes == canonical.len() as u64)
    {
        return Err(lineage_error());
    }
    Ok(())
}

/// Check transformation shape against retained original source bindings.
/// This is not a successful model receipt: publication must independently join
/// each compressor call and its original model input audit in the server store.
pub fn validate_summary_derivations(
    lineage: &ContextSummaryLineageV1,
    conversation: &[ChatMessage],
) -> Result<(), ModelContextError> {
    validate_summary_derivations_with_archive(lineage, conversation, 0, conversation.len())
}

pub fn validate_summary_derivations_with_archive(
    lineage: &ContextSummaryLineageV1,
    conversation: &[ChatMessage],
    archived_message_count: usize,
    through_end: usize,
) -> Result<(), ModelContextError> {
    let Some(last) = lineage.derivations.last() else {
        return Err(lineage_error());
    };
    if last.summary_envelope_id != lineage.envelope.envelope_id || last.sources != lineage.sources {
        return Err(lineage_error());
    }
    let mut previous_generation: Option<u32> = None;
    for step in &lineage.derivations {
        validate_source_bindings_with_archive(
            &step.sources,
            conversation,
            archived_message_count,
            through_end,
        )?;
        if step.export_authorization_id.trim().is_empty()
            || step.export_authorization_id.len() > 256
            || step.model_output_envelope_id.trim().is_empty()
            || step.model_output_digest_sha256.len() != 64
            || !step
                .model_output_digest_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || step.compression_input_envelope_id.trim().is_empty()
            || step.summary_envelope_id.trim().is_empty()
        {
            return Err(lineage_error());
        }
        if let Some(prior_gen) = previous_generation
            && step.generation <= prior_gen
        {
            return Err(lineage_error());
        }
        previous_generation = Some(step.generation);
    }
    Ok(())
}

fn source_binding_digest(
    envelope: &DataEnvelope,
    sources: &[ContextSummarySourceV1],
) -> Result<String, ModelContextError> {
    Ok(sha256_hex(&canonical_bytes(&(
        &envelope.envelope_id,
        sources,
    ))?))
}

fn authorize_sources(
    policy: &ModelEgressPolicy,
    sources: &[ContextSummarySourceV1],
    conversation: &[ChatMessage],
    history_exports: &OnceCell<HashSet<String>>,
) -> Result<Vec<DataEnvelope>, ModelContextError> {
    validate_source_bindings(sources, conversation)?;
    let messages = conversation_index(conversation)?;
    // All generations share this history and policy for just this authorization.
    let exports = history_exports.get_or_init(|| {
        #[cfg(test)]
        EXPORT_BUILDS.set(EXPORT_BUILDS.get() + 1);
        policy.history_export_ids(conversation)
    });
    sources
        .iter()
        .map(|source| {
            let message = messages
                .get(source.message_id.as_str())
                .ok_or_else(lineage_error)?;
            let mut normalized = (*message).clone();
            if !normalized.image_data_urls.is_empty() {
                crate::image_input::remove_image(&mut normalized);
            }
            #[cfg(test)]
            SOURCE_CHECKS.set(SOURCE_CHECKS.get() + 1);
            let authorized = policy
                .authorize_request_with_exports(
                    ModelRequest::text_only(vec![normalized], ResponseFormatSpec::None),
                    exports,
                )
                .map_err(|_| lineage_error())?;
            if authorized.request.messages.len() != 1 {
                return Err(lineage_error());
            }
            authorized
                .input_envelopes
                .into_iter()
                .next()
                .ok_or_else(lineage_error)
        })
        .collect()
}

const CHECKPOINT_AUTHORITY_MESSAGE_ID: &str = "checkpoint-authority";

/// Admit `bytes` labelled `envelope` to the current destination and return the
/// label the model would receive: the envelope itself, or its export projection.
fn authorize_bytes(
    policy: &ModelEgressPolicy,
    envelope: &DataEnvelope,
    bytes: &[u8],
) -> Result<DataEnvelope, ModelContextError> {
    let mut message = ChatMessage::text(
        CHECKPOINT_AUTHORITY_MESSAGE_ID,
        ChatRole::ContextSummary,
        std::str::from_utf8(bytes).map_err(|_| lineage_error())?,
    );
    message.set_label(Some(envelope.clone()));
    policy
        .authorize_request(ModelRequest::text_only(
            vec![message],
            ResponseFormatSpec::None,
        ))
        .map_err(|_| lineage_error())?
        .input_envelopes
        .into_iter()
        .next()
        .ok_or_else(lineage_error)
}

fn derive_projection(
    text: &str,
    inputs: &[DataEnvelope],
    tool: &str,
    generation: u32,
) -> Result<DataEnvelope, ModelContextError> {
    derive_projection_metadata(
        &sha256_hex(text.as_bytes()),
        text.len() as u64,
        inputs,
        tool,
        generation,
    )
}

fn derive_projection_metadata(
    digest: &str,
    size_bytes: u64,
    inputs: &[DataEnvelope],
    tool: &str,
    generation: u32,
) -> Result<DataEnvelope, ModelContextError> {
    // Bind the label identity to all input labels as well as transformed bytes.
    let binding = sha256_hex(&canonical_bytes(&(tool, generation, &digest, inputs))?);
    let content = ContentRef::ImmutableBlob {
        blob_id: format!("context-projection:{binding}"),
        sha256: digest.to_owned(),
        size_bytes,
        media_type: "application/json".into(),
    };
    let (mut envelope, _) = derive_conservatively(
        inputs,
        ConservativeDerivation {
            output_envelope_id: &format!("context-lineage:{binding}"),
            content,
            source_provider_id: "ai-agent-context",
            source_tool_name: tool,
            source_object_id: Some(&binding),
        },
    )
    .map_err(|_| lineage_error())?;
    // Preserve operation-reference deadlines in provenance metadata. Model
    // recollection ignores these deadlines; external action sinks do not.
    for input in inputs {
        if let ContentRef::EphemeralObservation {
            expires_at_unix_ms, ..
        } = &input.content
        {
            envelope.retention.expires_at_unix_ms = Some(
                envelope
                    .retention
                    .expires_at_unix_ms
                    .map_or(*expires_at_unix_ms, |expiry| {
                        expiry.min(*expires_at_unix_ms)
                    }),
            );
        }
    }
    envelope.validate().map_err(|_| lineage_error())?;
    Ok(envelope)
}

fn lineage_error() -> ModelContextError {
    ModelContextError::InvalidCheckpoint(
        "context source authorization is unavailable or stale".into(),
    )
}

#[cfg(test)]
mod safety_status_tests {
    use super::*;
    use crate::chat::{ChatRole, MessageSafetyReviewStatus, SafetyRetractionKind};
    use crate::content_safety::build_retracted_placeholder_message;

    #[test]
    fn source_binding_rejects_pending_and_accepts_retracted_placeholder() {
        let retracted = build_retracted_placeholder_message(
            "m-retracted".into(),
            ChatRole::Assistant,
            SafetyRetractionKind::SafetyUnavailable,
        );
        let binding = source_binding("m-retracted", &retracted).unwrap();
        assert_eq!(
            binding.envelope_id,
            retracted.data_envelope.as_ref().unwrap().envelope_id
        );

        let mut pending = retracted;
        pending.safety_review_status = Some(MessageSafetyReviewStatus::Pending);
        assert!(source_binding("m-retracted", &pending).is_err());
    }
}

#[cfg(test)]
mod tests;
