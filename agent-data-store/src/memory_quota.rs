use crate::entity::{
    agent_memory as memory, agent_memory_revision as revision, agent_memory_source as source,
    agent_quota as quota, agent_search_document as document, agent_search_term as term,
};
use crate::{AgentStoreError, increment, signed};
use desk_agent_protocol::ai_agent::user_instructions::AgentDataPolicy;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, QuerySelect,
    sea_query::Expr,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FactQuotaDelta {
    pub memory_records: i64,
    pub memory_body_bytes: i64,
    pub term_records: i64,
    pub metadata_bytes: i64,
}

impl FactQuotaDelta {
    pub fn checked_add(self, other: Self) -> Result<Self, AgentStoreError> {
        Ok(Self {
            memory_records: self
                .memory_records
                .checked_add(other.memory_records)
                .ok_or(AgentStoreError::Capacity)?,
            memory_body_bytes: self
                .memory_body_bytes
                .checked_add(other.memory_body_bytes)
                .ok_or(AgentStoreError::Capacity)?,
            term_records: self
                .term_records
                .checked_add(other.term_records)
                .ok_or(AgentStoreError::Capacity)?,
            metadata_bytes: self
                .metadata_bytes
                .checked_add(other.metadata_bytes)
                .ok_or(AgentStoreError::Capacity)?,
        })
    }
}

/// Excess amounts (`>= 0`) above policy limits caused by positive quota deltas.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FactQuotaOverflow {
    pub memory_records: i64,
    pub memory_body_bytes: i64,
    pub term_records: i64,
    pub metadata_bytes: i64,
}

impl FactQuotaOverflow {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

pub async fn overflow_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    reclaim: FactQuotaDelta,
    delta: FactQuotaDelta,
    policy: &AgentDataPolicy,
) -> Result<FactQuotaOverflow, AgentStoreError> {
    let row = quota::Entity::find()
        .filter(quota::Column::ActorId.eq(actor))
        .one(db)
        .await?
        .ok_or(AgentStoreError::Inaccessible)?;
    let after_records = after_refund(row.memory_records, reclaim.memory_records, 0)?;
    let after_bodies = after_refund(row.memory_body_bytes, reclaim.memory_body_bytes, 0)?;
    let after_terms = after_refund(row.term_records, reclaim.term_records, 0)?;
    let after_metadata = after_refund(row.metadata_bytes, reclaim.metadata_bytes, 8192)?;
    Ok(FactQuotaOverflow {
        memory_records: excess(
            after_records,
            delta.memory_records,
            0,
            policy.max_memory_records,
        )?,
        memory_body_bytes: excess(
            after_bodies,
            delta.memory_body_bytes,
            0,
            policy.max_memory_body_bytes,
        )?,
        term_records: excess(after_terms, delta.term_records, 0, policy.max_term_records)?,
        metadata_bytes: excess(
            after_metadata,
            delta.metadata_bytes,
            8192,
            policy.max_metadata_bytes,
        )?,
    })
}

fn after_refund(current: i64, refund: i64, minimum: i64) -> Result<i64, AgentStoreError> {
    if current < minimum {
        return Err(AgentStoreError::Invalid("invalid memory quota state"));
    }
    if refund > 0 {
        return Err(AgentStoreError::Inaccessible);
    }
    current
        .checked_add(refund)
        .filter(|next| *next >= minimum)
        .ok_or(AgentStoreError::Capacity)
}

fn excess(current: i64, delta: i64, minimum: i64, maximum: u64) -> Result<i64, AgentStoreError> {
    if current < minimum {
        return Err(AgentStoreError::Invalid("invalid memory quota state"));
    }
    if delta <= 0 {
        current
            .checked_add(delta)
            .filter(|next| *next >= minimum)
            .ok_or(AgentStoreError::Capacity)?;
        return Ok(0);
    }
    let max = signed(maximum)?;
    let sum = i128::from(current) + i128::from(delta);
    let over = sum - i128::from(max);
    if over > 0 {
        Ok(i64::try_from(over).unwrap_or(i64::MAX))
    } else {
        Ok(0)
    }
}

pub async fn apply_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    delta: FactQuotaDelta,
    policy: &AgentDataPolicy,
) -> Result<(), AgentStoreError> {
    apply_after_reclaim_on(db, actor, FactQuotaDelta::default(), delta, policy).await
}

pub async fn apply_after_reclaim_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    reclaim: FactQuotaDelta,
    delta: FactQuotaDelta,
    policy: &AgentDataPolicy,
) -> Result<(), AgentStoreError> {
    if reclaim == FactQuotaDelta::default() && delta == FactQuotaDelta::default() {
        return Ok(());
    }
    let mut select = quota::Entity::find().filter(quota::Column::ActorId.eq(actor));
    if db.get_database_backend() == DatabaseBackend::Postgres {
        select = select.lock_exclusive();
    }
    let row = select.one(db).await?.ok_or(AgentStoreError::Inaccessible)?;
    let records = project(
        after_refund(row.memory_records, reclaim.memory_records, 0)?,
        delta.memory_records,
        0,
        policy.max_memory_records,
    )?;
    let bodies = project(
        after_refund(row.memory_body_bytes, reclaim.memory_body_bytes, 0)?,
        delta.memory_body_bytes,
        0,
        policy.max_memory_body_bytes,
    )?;
    let terms = project(
        after_refund(row.term_records, reclaim.term_records, 0)?,
        delta.term_records,
        0,
        policy.max_term_records,
    )?;
    let metadata = project(
        after_refund(row.metadata_bytes, reclaim.metadata_bytes, 8192)?,
        delta.metadata_bytes,
        8192,
        policy.max_metadata_bytes,
    )?;
    let changed = quota::Entity::update_many()
        .col_expr(quota::Column::MemoryRecords, Expr::value(records))
        .col_expr(quota::Column::MemoryBodyBytes, Expr::value(bodies))
        .col_expr(quota::Column::TermRecords, Expr::value(terms))
        .col_expr(quota::Column::MetadataBytes, Expr::value(metadata))
        .col_expr(
            quota::Column::Revision,
            Expr::value(increment(row.revision)?),
        )
        .filter(quota::Column::ActorId.eq(actor))
        .filter(quota::Column::Revision.eq(row.revision))
        .filter(quota::Column::MemoryRecords.eq(row.memory_records))
        .filter(quota::Column::MemoryBodyBytes.eq(row.memory_body_bytes))
        .filter(quota::Column::TermRecords.eq(row.term_records))
        .filter(quota::Column::MetadataBytes.eq(row.metadata_bytes))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(())
}

fn project(current: i64, delta: i64, minimum: i64, maximum: u64) -> Result<i64, AgentStoreError> {
    if current < minimum {
        return Err(AgentStoreError::Invalid("invalid memory quota state"));
    }
    let next = current
        .checked_add(delta)
        .filter(|next| *next >= minimum)
        .ok_or(AgentStoreError::Capacity)?;
    if next > signed(maximum)? && delta > 0 {
        return Err(AgentStoreError::Capacity);
    }
    Ok(next)
}
fn bytes(slots: usize, enums: usize, texts: &[&str]) -> Result<i64, AgentStoreError> {
    let initial = slots
        .checked_mul(8)
        .and_then(|size| size.checked_add(enums * 32))
        .ok_or(AgentStoreError::Capacity)?;
    texts
        .iter()
        .try_fold(initial, |size, text| {
            size.checked_add(text.len())
                .ok_or(AgentStoreError::Capacity)
        })?
        .try_into()
        .map_err(|_| AgentStoreError::Capacity)
}
pub fn memory_body(row: &memory::Model) -> Result<i64, AgentStoreError> {
    bytes(
        0,
        0,
        &[
            &row.summary,
            &row.body,
            row.context.as_deref().unwrap_or(""),
        ],
    )
}
pub fn version_body(row: &revision::Model) -> Result<i64, AgentStoreError> {
    bytes(
        0,
        0,
        &[
            &row.summary,
            &row.body,
            row.context.as_deref().unwrap_or(""),
        ],
    )
}
pub fn memory_metadata(row: &memory::Model) -> Result<i64, AgentStoreError> {
    bytes(
        11,
        2,
        &[
            &row.memory_id,
            &row.actor_id,
            &row.scope_key,
            &row.device_ref,
        ],
    )
}
pub fn version_metadata(row: &revision::Model) -> Result<i64, AgentStoreError> {
    bytes(
        9,
        2,
        &[
            &row.memory_id,
            &row.actor_id,
            &row.producer_call_id,
            &row.tool_call_id,
            &row.logical_mutation_id,
            &row.dependencies_json,
        ],
    )
}
pub fn source_metadata(row: &source::Model) -> Result<i64, AgentStoreError> {
    bytes(
        12,
        1,
        &[
            &row.memory_id,
            &row.actor_id,
            &row.dependencies_json,
            &row.known_sources_json,
            &row.forget_sources_json,
            &row.retention_proof_json,
            &row.policy_json,
            row.source_device_json.as_deref().unwrap_or(""),
            &row.statement_timezone,
        ],
    )
}
pub fn document_metadata(row: &document::Model) -> Result<i64, AgentStoreError> {
    bytes(
        12,
        0,
        &[
            &row.document_id,
            &row.actor_id,
            &row.device_ref,
            &row.source_kind,
            &row.source_id,
            &row.root_conversation_id,
            &row.conversation_id,
        ],
    )
}
pub fn term_metadata(row: &term::Model) -> Result<i64, AgentStoreError> {
    bytes(3, 0, &[&row.actor_id, &row.document_id, &row.term])
}
