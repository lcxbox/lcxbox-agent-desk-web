//! Persisted read preparation. Callers retain the original actor/native transaction fence.

use super::{AgentStoreError, ensure_quota_on, increment, signed, unsigned};
use crate::entity::{agent_quota as quota, agent_read_projection as projection};
use desk_agent_protocol::ai_agent::{
    source::SourceReadPurpose, user_instructions::AgentDataPolicy,
};
use desk_diagnose_core::ai_agent::read_projection::{ReadProjectionKind, ReadProjectionProof};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, sea_query::Expr,
};

pub struct StoredProjection {
    pub row: projection::Model,
    pub proof: Box<ReadProjectionProof>,
}

/// Run under the original actor fence. All authority/source reads precede the
/// quota write; no original business writes may follow this storage operation.
/// A first accepted result is frozen rather than replaced by a retry's query.
pub async fn prepare_on<C: ConnectionTrait>(
    db: &C,
    proof: &ReadProjectionProof,
    content: &str,
    policy: &AgentDataPolicy,
    now: u64,
) -> Result<StoredProjection, AgentStoreError> {
    validate_prepare_inputs(proof, content, policy, now)?;
    if let Some(old) = find_logical_projection_on(db, proof).await? {
        return validate_replayable_old(old, proof, now);
    }
    insert_projection_on(db, proof, content, policy).await
}

/// Prepare or atomically replace an expired, unconsumed `current_memories` projection.
pub async fn prepare_current_memories_on<C: ConnectionTrait>(
    db: &C,
    proof: &ReadProjectionProof,
    content: &str,
    policy: &AgentDataPolicy,
    now: u64,
) -> Result<StoredProjection, AgentStoreError> {
    if proof.kind != ReadProjectionKind::CurrentMemories {
        return Err(AgentStoreError::Invalid(
            "expected current_memories read projection",
        ));
    }
    validate_prepare_inputs(proof, content, policy, now)?;
    if let Some(old) = find_logical_projection_on(db, proof).await? {
        let now_i64 = signed(now)?;
        let stored = decode_row(old)?;
        if stored.row.first_consumed_at_ms.is_none()
            && stored.row.revoked_at_ms.is_none()
            && stored.row.unused_until_ms <= now_i64
        {
            let current_memories_kind =
                desk_diagnose_core::model_message_labels::sources::CURRENT_MEMORIES;
            let deleted = projection::Entity::delete_many()
                .filter(projection::Column::Id.eq(stored.row.id))
                .filter(projection::Column::ActorId.eq(&proof.actor_id))
                .filter(projection::Column::Kind.eq(current_memories_kind))
                .filter(projection::Column::FirstConsumedAtMs.is_null())
                .filter(projection::Column::UnusedUntilMs.lte(now_i64))
                .exec(db)
                .await?;
            if deleted.rows_affected == 1 {
                let refund = metadata_bytes(&stored.row)?;
                refund_existing_metadata_on(db, &stored.row.actor_id, refund).await?;
            } else {
                let Some(reloaded) =
                    load_on(db, &proof.actor_id, &stored.row.projection_id).await?
                else {
                    return Err(AgentStoreError::Invalid(
                        "original agent read is no longer replayable",
                    ));
                };
                return check_replayable(&reloaded, proof, now).map(|()| reloaded);
            }
        } else {
            return check_replayable(&stored, proof, now).map(|()| stored);
        }
    }
    insert_projection_on(db, proof, content, policy).await
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimedUnusedProjections {
    pub reclaimed: u64,
    pub refunded_bytes: i64,
    pub has_more: bool,
}

/// Delete expired, unconsumed `current_memories` projections for an actor and refund metadata quota.
pub async fn reclaim_expired_unused_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: u64,
    limit: u64,
) -> Result<ReclaimedUnusedProjections, AgentStoreError> {
    if limit == 0 {
        return Ok(ReclaimedUnusedProjections::default());
    }
    let now_i64 = signed(now)?;
    let current_memories_kind = desk_diagnose_core::model_message_labels::sources::CURRENT_MEMORIES;
    let mut rows = projection::Entity::find()
        .filter(projection::Column::ActorId.eq(actor))
        .filter(projection::Column::Kind.eq(current_memories_kind))
        .filter(projection::Column::FirstConsumedAtMs.is_null())
        .filter(projection::Column::UnusedUntilMs.lte(now_i64))
        .order_by_asc(projection::Column::UnusedUntilMs)
        .order_by_asc(projection::Column::Id)
        .limit(limit.saturating_add(1))
        .all(db)
        .await?;
    let has_more = rows.len() as u64 > limit;
    rows.truncate(limit as usize);

    let mut summary = ReclaimedUnusedProjections {
        reclaimed: 0,
        refunded_bytes: 0,
        has_more,
    };
    for row in rows {
        let bytes = metadata_bytes(&row)?;
        let deleted = projection::Entity::delete_many()
            .filter(projection::Column::Id.eq(row.id))
            .filter(projection::Column::ActorId.eq(actor))
            .filter(projection::Column::Kind.eq(current_memories_kind))
            .filter(projection::Column::FirstConsumedAtMs.is_null())
            .filter(projection::Column::UnusedUntilMs.lte(now_i64))
            .exec(db)
            .await?;
        if deleted.rows_affected == 1 {
            summary.reclaimed += 1;
            summary.refunded_bytes = summary
                .refunded_bytes
                .checked_add(bytes)
                .ok_or(AgentStoreError::Invalid("metadata refund overflow"))?;
        }
    }
    if summary.refunded_bytes > 0 {
        refund_existing_metadata_on(db, actor, summary.refunded_bytes).await?;
    }
    Ok(summary)
}

fn validate_prepare_inputs(
    proof: &ReadProjectionProof,
    content: &str,
    policy: &AgentDataPolicy,
    now: u64,
) -> Result<(), AgentStoreError> {
    proof
        .validate_cached_result(content)
        .map_err(AgentStoreError::Invalid)?;
    policy.validate().map_err(AgentStoreError::Invalid)?;
    if proof.usage.policy_revision != policy.revision || !proof.preparation_available(now, None) {
        return Err(AgentStoreError::Invalid(
            "agent read preparation policy or time changed",
        ));
    }
    Ok(())
}

async fn find_logical_projection_on<C: ConnectionTrait>(
    db: &C,
    proof: &ReadProjectionProof,
) -> Result<Option<projection::Model>, AgentStoreError> {
    Ok(projection::Entity::find()
        .filter(projection::Column::ActorId.eq(&proof.actor_id))
        .filter(projection::Column::RootConversationId.eq(&proof.root_conversation_id))
        .filter(projection::Column::RetrievalEpisodeId.eq(&proof.usage.retrieval_episode_id))
        .filter(projection::Column::LogicalCallId.eq(&proof.logical_call_id))
        .one(db)
        .await?)
}

fn check_replayable(
    stored: &StoredProjection,
    proof: &ReadProjectionProof,
    now: u64,
) -> Result<(), AgentStoreError> {
    if !stored.proof.same_logical_input(proof)
        || stored.proof.usage.policy_revision != proof.usage.policy_revision
        || stored.proof.usage.control_generation != proof.usage.control_generation
        || stored.proof.usage.memory_state_generation != proof.usage.memory_state_generation
        || stored.row.revoked_at_ms.is_some()
        || stored.row.result_json.is_none()
        || !stored.proof.preparation_available(
            now,
            stored.row.first_consumed_at_ms.map(unsigned).transpose()?,
        )
    {
        return Err(AgentStoreError::Invalid(
            "original agent read is no longer replayable",
        ));
    }
    Ok(())
}

fn validate_replayable_old(
    old: projection::Model,
    proof: &ReadProjectionProof,
    now: u64,
) -> Result<StoredProjection, AgentStoreError> {
    let stored = decode_row(old)?;
    check_replayable(&stored, proof, now)?;
    Ok(stored)
}

async fn insert_projection_on<C: ConnectionTrait>(
    db: &C,
    proof: &ReadProjectionProof,
    content: &str,
    policy: &AgentDataPolicy,
) -> Result<StoredProjection, AgentStoreError> {
    let proof_json = serde_json::to_string(proof)
        .map_err(|_| AgentStoreError::Invalid("invalid agent read proof"))?;
    let row = projection::Model {
        id: 0,
        projection_id: proof.usage.projection_id.clone(),
        actor_id: proof.actor_id.clone(),
        root_conversation_id: proof.root_conversation_id.clone(),
        retrieval_episode_id: proof.usage.retrieval_episode_id.clone(),
        kind: kind(proof.kind).into(),
        logical_call_id: proof.logical_call_id.clone(),
        producer_message_id: proof.producer_message_id.clone(),
        tool_call_id: proof.tool_call_id.clone(),
        source_envelope_id: proof.source_envelope.envelope_id.clone(),
        purpose: purpose(proof.usage.purpose).into(),
        proof_json,
        result_json: Some(content.into()),
        created_at_ms: signed(proof.created_at_unix_ms)?,
        unused_until_ms: signed(proof.unused_until_unix_ms)?,
        first_consumed_at_ms: None,
        last_consumed_at_ms: None,
        revoked_at_ms: None,
        revision: 1,
    };
    adjust_metadata_on(
        db,
        &row.actor_id,
        metadata_bytes(&row)?,
        Some(policy.max_metadata_bytes),
    )
    .await?;
    let mut active: projection::ActiveModel = row.into();
    active.id = sea_orm::ActiveValue::NotSet;
    decode_row(active.insert(db).await?)
}

/// Indexed identity lookup only. This does not authorize the source for a model.
pub async fn load_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    projection_id: &str,
) -> Result<Option<StoredProjection>, AgentStoreError> {
    projection::Entity::find()
        .filter(projection::Column::ActorId.eq(actor))
        .filter(projection::Column::ProjectionId.eq(projection_id))
        .one(db)
        .await?
        .map(decode_row)
        .transpose()
}

/// Reread the original identity and reuse its decoded proof only while every
/// raw field remains unchanged. Current use-ledger checks stay with the caller.
pub async fn validate_unchanged_on<C: ConnectionTrait>(
    db: &C,
    expected: &StoredProjection,
) -> Result<(), AgentStoreError> {
    if projection::Entity::find()
        .filter(projection::Column::ActorId.eq(&expected.row.actor_id))
        .filter(projection::Column::ProjectionId.eq(&expected.row.projection_id))
        .one(db)
        .await?
        .as_ref()
        != Some(&expected.row)
    {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(())
}

pub fn decode_row(row: projection::Model) -> Result<StoredProjection, AgentStoreError> {
    let proof = ReadProjectionProof::decode_snapshot(&row.proof_json, row.result_json.as_deref())
        .map_err(AgentStoreError::Invalid)?;
    if row.revision <= 0
        || row.projection_id != proof.usage.projection_id
        || row.actor_id != proof.actor_id
        || row.root_conversation_id != proof.root_conversation_id
        || row.retrieval_episode_id != proof.usage.retrieval_episode_id
        || row.kind != kind(proof.kind)
        || row.logical_call_id != proof.logical_call_id
        || row.producer_message_id != proof.producer_message_id
        || row.tool_call_id != proof.tool_call_id
        || row.source_envelope_id != proof.source_envelope.envelope_id
        || row.purpose != purpose(proof.usage.purpose)
        || unsigned(row.created_at_ms)? != proof.created_at_unix_ms
        || unsigned(row.unused_until_ms)? != proof.unused_until_unix_ms
        || row.first_consumed_at_ms.is_some() != row.last_consumed_at_ms.is_some()
    {
        return Err(AgentStoreError::Invalid(
            "stored agent read binding changed",
        ));
    }
    if let (Some(first), Some(last)) = (row.first_consumed_at_ms, row.last_consumed_at_ms)
        && (first < row.created_at_ms || first >= row.unused_until_ms || last < first)
    {
        return Err(AgentStoreError::Invalid(
            "stored agent read consumption changed",
        ));
    }
    Ok(StoredProjection { row, proof })
}

/// Logical UTF-8 metadata accounting. Every scalar slot has a fixed charge;
/// source text cached in result_json is charged until it is explicitly released.
pub fn metadata_bytes(row: &projection::Model) -> Result<i64, AgentStoreError> {
    let fields = [
        &row.projection_id,
        &row.actor_id,
        &row.root_conversation_id,
        &row.retrieval_episode_id,
        &row.kind,
        &row.logical_call_id,
        &row.source_envelope_id,
        &row.purpose,
        &row.proof_json,
    ];
    let bytes = fields
        .iter()
        .try_fold(7 * 8_usize, |sum, field| sum.checked_add(field.len()))
        .and_then(|sum| sum.checked_add(row.producer_message_id.as_ref().map_or(0, String::len)))
        .and_then(|sum| sum.checked_add(row.tool_call_id.as_ref().map_or(0, String::len)))
        .and_then(|sum| sum.checked_add(row.result_json.as_ref().map_or(0, String::len)))
        .ok_or(AgentStoreError::Invalid(
            "agent projection metadata size overflow",
        ))?;
    i64::try_from(bytes)
        .map_err(|_| AgentStoreError::Invalid("agent projection metadata size overflow"))
}

/// Actor fencing is held by the caller. A failed CAS invalidates the entire
/// transaction; no caller may commit the cache mutation after this returns Err.
pub async fn adjust_metadata_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    delta: i64,
    maximum: Option<u64>,
) -> Result<(), AgentStoreError> {
    ensure_quota_on(db, actor).await?;
    change_metadata_on(db, actor, delta, maximum, false).await
}

/// Retention owns all original native locks and has finished their mutations.
/// Never recreate a quota partition already removed by account deletion. A
/// missing partition grants no data access and has no remaining charge to refund.
pub async fn refund_existing_metadata_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    bytes: i64,
) -> Result<(), AgentStoreError> {
    if bytes <= 0 {
        return Err(AgentStoreError::Invalid("metadata refund must be positive"));
    }
    change_metadata_on(db, actor, -bytes, None, true).await
}

async fn change_metadata_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    delta: i64,
    maximum: Option<u64>,
    missing_allowed: bool,
) -> Result<(), AgentStoreError> {
    let mut select = quota::Entity::find().filter(quota::Column::ActorId.eq(actor));
    if db.get_database_backend() == DatabaseBackend::Postgres {
        select = select.lock_exclusive();
    }
    let Some(row) = select.one(db).await? else {
        return if missing_allowed {
            Ok(())
        } else {
            Err(AgentStoreError::Invalid("missing agent metadata quota"))
        };
    };
    let next = row
        .metadata_bytes
        .checked_add(delta)
        .filter(|value| *value >= 8192)
        .ok_or(AgentStoreError::Invalid(
            "agent metadata accounting underflow or overflow",
        ))?;
    if maximum.is_some_and(|limit| next as u64 > limit) {
        return Err(AgentStoreError::Capacity);
    }
    let changed = quota::Entity::update_many()
        .col_expr(quota::Column::MetadataBytes, Expr::value(next))
        .col_expr(
            quota::Column::Revision,
            Expr::value(increment(row.revision)?),
        )
        .filter(quota::Column::ActorId.eq(actor))
        .filter(quota::Column::Revision.eq(row.revision))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(AgentStoreError::Invalid("agent metadata quota changed"));
    }
    Ok(())
}

fn kind(value: ReadProjectionKind) -> &'static str {
    match value {
        ReadProjectionKind::Tool => "tool",
        ReadProjectionKind::CurrentMemories => {
            desk_diagnose_core::model_message_labels::sources::CURRENT_MEMORIES
        }
    }
}

fn purpose(value: SourceReadPurpose) -> &'static str {
    match value {
        SourceReadPurpose::OwnerHistory => "owner_history",
        SourceReadPurpose::ModelHistory => "model_history",
        SourceReadPurpose::MemoryEvidence => "memory_evidence",
        SourceReadPurpose::ModelMemory => "model_memory",
    }
}

/// Read original observation metadata of an accepted conversation snapshot.
/// This proves what the original model observed; live fact-source eligibility
/// remains the caller's responsibility and grants no model-send authorization.
pub async fn load_conversation_snapshot_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
    device: &str,
    label: &desk_agent_protocol::data_lineage::DataEnvelope,
) -> Result<StoredProjection, AgentStoreError> {
    let id = label
        .provenance
        .source_object_id
        .as_deref()
        .ok_or(AgentStoreError::Inaccessible)?;
    let stored = load_on(db, actor, id)
        .await?
        .ok_or(AgentStoreError::Inaccessible)?;
    if stored.row.first_consumed_at_ms.is_none()
        || stored.proof.root_conversation_id != conversation
        || stored.proof.source_device_ref != device
        || stored
            .proof
            .snapshot_envelope()
            .map_err(AgentStoreError::Invalid)?
            != *label
    {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(stored)
}
