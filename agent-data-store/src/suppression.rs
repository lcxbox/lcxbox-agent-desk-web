//! Indexed exact-fragment suppression. It is independent of owner history viewing.

use super::{AgentStoreError, signed};
use crate::entity::{
    agent_data_authorization as authorization, agent_memory_use as memory_use,
    agent_source_suppression as suppression, agent_source_use as source_use,
};
use desk_agent_protocol::ai_agent::source::HistoryDependency;
use desk_diagnose_core::ai_agent::memory_control::{KnownMemorySource, canonical_sources};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect, QueryTrait,
    sea_query::{Expr, OnConflict},
};

/// Run under the actor's original control fence. Identity-only rows do not store
/// remembered content. The caller accounts for the returned metadata delta after
/// its final original business write and rolls back this entire transaction on error.
pub async fn suppress_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    known: &[KnownMemorySource],
    cutoff: i64,
    generation: i64,
    now: i64,
) -> Result<i64, AgentStoreError> {
    if cutoff <= 0 || generation <= 0 || now <= 0 {
        return Err(AgentStoreError::Invalid(
            "invalid source suppression control",
        ));
    }
    let known = canonical_sources(known.to_vec()).map_err(AgentStoreError::Invalid)?;
    if known.is_empty() {
        return Ok(0);
    }
    let mut existing = std::collections::BTreeSet::new();
    for chunk in known.chunks(64) {
        let mut exact = Condition::any();
        for source in chunk {
            exact = exact.add(known_condition(source)?);
        }
        let old = suppression::Entity::find()
            .filter(suppression::Column::ActorId.eq(actor))
            .filter(exact)
            .limit(chunk.len() as u64 + 1)
            .all(db)
            .await?;
        for row in old {
            if row.cutoff_input_seq <= 0
                || row.cutoff_input_seq > cutoff
                || row.control_generation <= 0
                || row.control_generation > generation
                || row.created_at_ms <= 0
                || !existing.insert((row.source_id, row.source_revision, row.origin_id))
            {
                return Err(AgentStoreError::Invalid(
                    "stored source suppression changed",
                ));
            }
        }
    }
    let mut delta = 0_i64;
    for chunk in known.chunks(64) {
        let mut rows = Vec::with_capacity(chunk.len());
        for source in chunk {
            let revision = signed(source.revision)?;
            let row = suppression::Model {
                id: 0,
                actor_id: actor.into(),
                source_id: source.source_id.clone(),
                source_revision: revision,
                origin_id: source.origin_id,
                cutoff_input_seq: cutoff,
                control_generation: generation,
                created_at_ms: now,
            };
            if !existing.contains(&(row.source_id.clone(), row.source_revision, row.origin_id)) {
                delta =
                    delta
                        .checked_add(metadata_bytes(&row)?)
                        .ok_or(AgentStoreError::Invalid(
                            "source suppression metadata overflow",
                        ))?;
            }
            let mut active: suppression::ActiveModel = row.into();
            active.id = sea_orm::ActiveValue::NotSet;
            rows.push(active);
        }
        suppression::Entity::insert_many(rows)
            .on_conflict(
                OnConflict::columns([
                    suppression::Column::ActorId,
                    suppression::Column::SourceId,
                    suppression::Column::SourceRevision,
                    suppression::Column::OriginId,
                ])
                .update_columns([
                    suppression::Column::CutoffInputSeq,
                    suppression::Column::ControlGeneration,
                ])
                .to_owned(),
            )
            .exec_without_returning(db)
            .await?;
    }
    for chunk in known.chunks(64) {
        let mut used_sources = Condition::any();
        for source in chunk {
            used_sources = used_sources.add(
                Condition::all()
                    .add(source_use::Column::SourceId.eq(&source.source_id))
                    .add(source_use::Column::SourceRevision.eq(signed(source.revision)?)),
            );
        }
        let projections = source_use::Entity::find()
            .select_only()
            .column(source_use::Column::ProjectionId)
            .filter(source_use::Column::ActorId.eq(actor))
            .filter(used_sources)
            .into_query();
        authorization::Entity::update_many()
            .col_expr(authorization::Column::RevokedAtMs, Expr::value(Some(now)))
            .filter(authorization::Column::ActorId.eq(actor))
            .filter(authorization::Column::RevokedAtMs.is_null())
            .filter(authorization::Column::ProjectionId.in_subquery(projections))
            .exec(db)
            .await?;
    }
    Ok(delta)
}

/// Indexed by the full immutable fragment identity. A shared message/origin is
/// deliberately insufficient; no actor-wide tombstone JSON scan is performed.
pub async fn suppressed_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    dependency: &HistoryDependency,
) -> Result<bool, AgentStoreError> {
    suppressed_known_on(
        db,
        actor,
        &KnownMemorySource {
            source_id: dependency.source_id.clone(),
            revision: dependency.source_revision,
            origin_id: dependency.origin_id,
        },
    )
    .await
}

pub async fn suppressed_known_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    source: &KnownMemorySource,
) -> Result<bool, AgentStoreError> {
    Ok(known_row_on(db, actor, source).await?.is_some())
}

pub async fn known_row_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    source: &KnownMemorySource,
) -> Result<Option<suppression::Model>, AgentStoreError> {
    source.validate().map_err(AgentStoreError::Invalid)?;
    let row = suppression::Entity::find()
        .filter(suppression::Column::ActorId.eq(actor))
        .filter(suppression::Column::SourceId.eq(&source.source_id))
        .filter(suppression::Column::SourceRevision.eq(signed(source.revision)?))
        .filter(suppression::Column::OriginId.eq(source.origin_id))
        .one(db)
        .await?;
    Ok(row)
}

pub async fn revoke_memory_uses_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    memory: &str,
    through: i64,
    now: i64,
) -> Result<(), AgentStoreError> {
    let projections = memory_use::Entity::find()
        .select_only()
        .column(memory_use::Column::ProjectionId)
        .filter(memory_use::Column::ActorId.eq(actor))
        .filter(memory_use::Column::MemoryId.eq(memory))
        .filter(memory_use::Column::MemoryRevision.lte(through))
        .into_query();
    authorization::Entity::update_many()
        .col_expr(authorization::Column::RevokedAtMs, Expr::value(Some(now)))
        .filter(authorization::Column::ActorId.eq(actor))
        .filter(authorization::Column::RevokedAtMs.is_null())
        .filter(authorization::Column::ProjectionId.in_subquery(projections))
        .exec(db)
        .await?;
    Ok(())
}

fn known_condition(source: &KnownMemorySource) -> Result<Condition, AgentStoreError> {
    source.validate().map_err(AgentStoreError::Invalid)?;
    Ok(Condition::all()
        .add(suppression::Column::SourceId.eq(&source.source_id))
        .add(suppression::Column::SourceRevision.eq(signed(source.revision)?))
        .add(suppression::Column::OriginId.eq(source.origin_id)))
}

pub fn metadata_bytes(row: &suppression::Model) -> Result<i64, AgentStoreError> {
    let bytes = [&row.actor_id, &row.source_id]
        .iter()
        .try_fold(6 * 8_usize, |sum, field| sum.checked_add(field.len()))
        .ok_or(AgentStoreError::Invalid("source suppression size overflow"))?;
    i64::try_from(bytes).map_err(|_| AgentStoreError::Invalid("source suppression size overflow"))
}

/// Exact bounded control rows for a writer's original source set.
pub async fn matching_rows_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    known: &[KnownMemorySource],
) -> Result<Vec<suppression::Model>, AgentStoreError> {
    let known = canonical_sources(known.to_vec()).map_err(AgentStoreError::Invalid)?;
    if known.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for chunk in known.chunks(64) {
        let mut exact = Condition::any();
        for source in chunk {
            exact = exact.add(known_condition(source)?);
        }
        let found = suppression::Entity::find()
            .filter(suppression::Column::ActorId.eq(actor))
            .filter(exact)
            .limit(chunk.len() as u64 + 1)
            .all(db)
            .await?;
        rows.extend(found);
        if rows.len() > known.len() {
            return Err(AgentStoreError::Inaccessible);
        }
    }
    Ok(rows)
}
