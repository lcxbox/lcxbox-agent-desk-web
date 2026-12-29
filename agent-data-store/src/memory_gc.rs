//! Bounded two-tier memory reclamation, expired revision cleanup, idle TTL, and LRU eviction.
//! Never deletes `agent_memory_use` rows so native-export audits remain intact.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use crate::entity::{
    agent_citation as citation, agent_control_receipt as control_receipt,
    agent_data_authorization as authorization, agent_history as history, agent_memory as memory,
    agent_memory_revision as revision, agent_memory_source as source,
    agent_memory_tombstone as tombstone, agent_memory_use as memory_use,
    agent_model_output as model_output, agent_read_projection as read_projection,
    agent_runtime as runtime, agent_source_use as source_use,
};
use crate::{
    AgentStoreError, increment, memory_index, memory_quota as quota,
    memory_quota::{FactQuotaDelta, FactQuotaOverflow},
    signed, suppression,
};
use desk_agent_protocol::ai_agent::{
    source::HistoryDependency, user_instructions::AgentDataPolicy,
};
use desk_diagnose_core::ai_agent::memory_control::KnownMemorySource;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, ExprTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::{Condition, Expr, IntoCondition, Query},
};

const MAX_WRITE_LRU_EVICTIONS: usize = 64;
const MAX_WRITE_SCAN_MULTIPLIER: u64 = 2;

/// Host lookup for live agent sessions that still pin consumed memories or sources.
#[async_trait::async_trait]
pub trait MemorySessionLiveness<C: ConnectionTrait>: Sync {
    async fn any_live_session_on(
        &self,
        db: &C,
        actor: &str,
        conversation_ids: &[String],
    ) -> Result<bool, AgentStoreError>;
}

/// Summary returned by scheduled or write-time reclamation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemoryGcOutcome {
    pub refunded: FactQuotaDelta,
    pub has_more: bool,
    pub reclaimed_records: u64,
    pub cleared_stubs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictMode {
    Forgotten,
    IdleOrLru,
}

impl EvictMode {
    fn is_forgotten(self) -> bool {
        matches!(self, Self::Forgotten)
    }
}

/// External dependency graph across non-forgotten, body-bearing revisions and sources.
#[derive(Default)]
struct ExternalReferenceIndex {
    sources: Vec<SourceRefOwner>,
}

struct SourceRefOwner {
    memory_id: String,
    revision: i64,
    referenced_ids: BTreeSet<String>,
    corrupted: bool,
}

#[derive(Default)]
struct LazyExternalRefs {
    loaded: Option<ExternalReferenceIndex>,
}

impl LazyExternalRefs {
    fn new() -> Self {
        Self { loaded: None }
    }

    async fn get<C: ConnectionTrait>(
        &mut self,
        db: &C,
        actor: &str,
    ) -> Result<&ExternalReferenceIndex, AgentStoreError> {
        if self.loaded.is_none() {
            self.loaded = Some(ExternalReferenceIndex::load(db, actor).await?);
        }
        Ok(self.loaded.as_ref().expect("loaded above"))
    }

    fn clear_owner(&mut self, memory_id: &str, only_revision: Option<i64>) {
        if let Some(loaded) = self.loaded.as_mut() {
            loaded.clear_owner(memory_id, only_revision);
        }
    }
}

impl ExternalReferenceIndex {
    async fn load<C: ConnectionTrait>(db: &C, actor: &str) -> Result<Self, AgentStoreError> {
        let rev_rows = revision::Entity::find()
            .select_only()
            .column(revision::Column::MemoryId)
            .column(revision::Column::Revision)
            .column(revision::Column::DependenciesJson)
            .filter(revision::Column::ActorId.eq(actor))
            .filter(revision::Column::Status.ne("forgotten"))
            .filter(revision::Column::Body.ne(""))
            .filter(revision::Column::DependenciesJson.ne("[]"))
            .into_tuple::<(String, i64, String)>()
            .all(db)
            .await?;
        let mut sources = Vec::with_capacity(rev_rows.len());
        for (memory_id, revision_num, deps_json) in rev_rows {
            let mut ids = BTreeSet::new();
            let corrupted = match serde_json::from_str::<Vec<HistoryDependency>>(&deps_json) {
                Ok(deps) => {
                    for dep in deps {
                        ids.insert(dep.source_id);
                    }
                    false
                }
                Err(_) => true,
            };
            if corrupted || !ids.is_empty() {
                sources.push(SourceRefOwner {
                    memory_id,
                    revision: revision_num,
                    referenced_ids: ids,
                    corrupted,
                });
            }
        }
        let src_rows = source::Entity::find()
            .select_only()
            .column(source::Column::MemoryId)
            .column(source::Column::MemoryRevision)
            .column(source::Column::DependenciesJson)
            .column(source::Column::KnownSourcesJson)
            .filter(source::Column::ActorId.eq(actor))
            .filter(source::Column::BodyClearedAtMs.is_null())
            .filter(source::Column::RevokedAtMs.is_null())
            .filter(
                Condition::any()
                    .add(source::Column::DependenciesJson.ne("[]"))
                    .add(source::Column::KnownSourcesJson.ne("[]")),
            )
            .into_tuple::<(String, i64, String, String)>()
            .all(db)
            .await?;
        for (memory_id, memory_revision, deps_json, known_json) in src_rows {
            let mut ids = BTreeSet::new();
            let mut corrupted = false;
            match serde_json::from_str::<Vec<HistoryDependency>>(&deps_json) {
                Ok(deps) => {
                    for dep in deps {
                        ids.insert(dep.source_id);
                    }
                }
                Err(_) => corrupted = true,
            }
            match serde_json::from_str::<Vec<KnownMemorySource>>(&known_json) {
                Ok(known) => {
                    for k in known {
                        ids.insert(k.source_id);
                    }
                }
                Err(_) => corrupted = true,
            }
            if corrupted || !ids.is_empty() {
                sources.push(SourceRefOwner {
                    memory_id,
                    revision: memory_revision,
                    referenced_ids: ids,
                    corrupted,
                });
            }
        }
        Ok(Self { sources })
    }

    fn references_any(
        &self,
        candidate_memory_id: &str,
        only_revision: Option<i64>,
        source_ids: &BTreeSet<String>,
    ) -> bool {
        if source_ids.is_empty() && !self.sources.iter().any(|s| s.corrupted) {
            return false;
        }
        for owner in &self.sources {
            if owner.memory_id == candidate_memory_id
                && only_revision.is_none_or(|rev| owner.revision == rev)
            {
                continue;
            }
            if owner.corrupted
                || owner
                    .referenced_ids
                    .iter()
                    .any(|id| source_ids.contains(id))
            {
                return true;
            }
        }
        false
    }

    /// Drop references owned by the cleared/deleted target after its own body is removed.
    fn clear_owner(&mut self, memory_id: &str, only_revision: Option<i64>) {
        self.sources.retain(|owner| {
            !(owner.memory_id == memory_id && only_revision.is_none_or(|rev| owner.revision == rev))
        });
    }
}

/// Reclaims expired historical revisions for a single memory before counting `max_memory_revisions_per_fact`.
pub fn reclaim_expired_revisions_for_fact_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    memory_id: &'a str,
    now: u64,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<FactQuotaDelta, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| {
        let future = async move {
            let now_i64 = signed(now)?;
            let Some(head) = memory::Entity::find()
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::MemoryId.eq(memory_id))
                .one(db)
                .await?
            else {
                return Ok(FactQuotaDelta::default());
            };
            let expired = revision::Entity::find()
                .filter(revision::Column::ActorId.eq(actor))
                .filter(revision::Column::MemoryId.eq(memory_id))
                .filter(revision::Column::Revision.lt(head.revision))
                .filter(revision::Column::Body.ne(""))
                .filter(revision::Column::ExpiresAtMs.is_not_null())
                .filter(revision::Column::ExpiresAtMs.lte(now_i64))
                .order_by_asc(revision::Column::Revision)
                .all(db)
                .await?;
            if expired.is_empty() {
                return Ok(FactQuotaDelta::default());
            }
            let has_projection = has_active_projection_on(db, actor, now_i64).await?;
            let mut ext_refs = LazyExternalRefs::new();
            let mut refunded = FactQuotaDelta::default();
            for rev in expired {
                let delta = reclaim_revision_on(
                    db,
                    actor,
                    rev,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                refunded = refunded.checked_add(delta)?;
            }
            Ok(refunded)
        };
        #[cfg(test)]
        assert!(std::mem::size_of_val(&future) <= 16 * 1024);
        future
    })
}

/// Write-time reclamation & bounded LRU eviction when inserting/updating a memory would exceed quota.
/// Does NOT mutate `agent_runtime`; the caller updates `agent_runtime` in its single atomic CAS.
pub fn reclaim_for_write_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    exclude_memory_id: Option<&'a str>,
    mut overflow: FactQuotaOverflow,
    policy: &'a AgentDataPolicy,
    now: u64,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<FactQuotaDelta, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| {
        let future = async move {
            if overflow.is_empty() {
                return Ok(FactQuotaDelta::default());
            }
            let now_i64 = signed(now)?;
            let batch = MAX_WRITE_LRU_EVICTIONS as u64;
            let has_projection = has_active_projection_on(db, actor, now_i64).await?;
            let mut ext_refs = LazyExternalRefs::new();
            let mut total = FactQuotaDelta::default();

            // 1. Clean already-forgotten memories (`body != ''`).
            let forgotten = memory::Entity::find()
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::Status.eq("forgotten"))
                .filter(memory::Column::Body.ne(""))
                .order_by_asc(memory::Column::UpdatedAtMs)
                .order_by_asc(memory::Column::Id)
                .limit(batch)
                .all(db)
                .await?;
            let mut had_forgotten_work = false;
            for row in forgotten {
                if overflow.is_empty() {
                    break;
                }
                let delta = reclaim_memory_on(
                    db,
                    actor,
                    row,
                    EvictMode::Forgotten,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                if delta != FactQuotaDelta::default() {
                    had_forgotten_work = true;
                }
                total = total.checked_add(delta)?;
                apply_refund_to_overflow(&mut overflow, delta);
            }
            if had_forgotten_work {
                update_cleared_receipts_on(db, actor).await?;
            }
            if overflow.is_empty() {
                return Ok(total);
            }

            // 2. Clean expired historical revisions (`expires_at_ms <= now`, `body != ''`).
            let expired_revs = find_expired_old_revisions_on(db, actor, now_i64, batch).await?;
            for rev in expired_revs {
                if overflow.is_empty() {
                    break;
                }
                let delta = reclaim_revision_on(
                    db,
                    actor,
                    rev,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                total = total.checked_add(delta)?;
                apply_refund_to_overflow(&mut overflow, delta);
            }
            if overflow.is_empty() {
                return Ok(total);
            }

            // 2b. If metadata_bytes still overflows, delete unpinned stubs before touching active memories.
            if overflow.metadata_bytes > 0 {
                let delta = reclaim_unpinned_stubs_pass_on(
                    db,
                    actor,
                    now_i64,
                    batch,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                    Some(&mut overflow),
                )
                .await?;
                total = total.checked_add(delta.0)?;
            }
            if overflow.is_empty() {
                return Ok(total);
            }

            // 3. Evict idle active memories when `memory_idle_ttl_days > 0`.
            if policy.memory_idle_ttl_days > 0 {
                let idle = find_idle_active_memories_on(
                    db,
                    actor,
                    policy,
                    now_i64,
                    batch,
                    exclude_memory_id,
                )
                .await?;
                for row in idle {
                    if overflow.is_empty() {
                        break;
                    }
                    let delta = evict_active_memory_on(
                        db,
                        actor,
                        row,
                        now_i64,
                        has_projection,
                        &mut ext_refs,
                        session_liveness,
                    )
                    .await?;
                    total = total.checked_add(delta)?;
                    apply_refund_to_overflow(&mut overflow, delta);
                }
                if overflow.is_empty() {
                    return Ok(total);
                }
            }

            // 4. Bounded LRU eviction over remaining active memories (`body != ''`), excluding `Update` target.
            let scan_limit = batch.saturating_mul(MAX_WRITE_SCAN_MULTIPLIER);
            let mut query = memory::Entity::find()
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::Status.eq("active"))
                .filter(memory::Column::Body.ne(""));
            if let Some(target_id) = exclude_memory_id {
                query = query.filter(memory::Column::MemoryId.ne(target_id));
            }
            let lru = query
                .order_by_asc(memory::Column::LastAccessedAtMs)
                .order_by_asc(memory::Column::MemoryId)
                .limit(scan_limit)
                .all(db)
                .await?;
            let mut evictions = 0_usize;
            for row in lru {
                if overflow.is_empty() || evictions >= MAX_WRITE_LRU_EVICTIONS {
                    break;
                }
                let delta = evict_active_memory_on(
                    db,
                    actor,
                    row,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                if delta.memory_records < 0 || delta.memory_body_bytes < 0 {
                    evictions += 1;
                }
                total = total.checked_add(delta)?;
                apply_refund_to_overflow(&mut overflow, delta);
            }

            Ok(total)
        };
        #[cfg(test)]
        assert!(std::mem::size_of_val(&future) <= 16 * 1024);
        future
    })
}

/// Scheduled GC pass invoked inside host `output_archive::gc::collect_on`.
pub fn collect_scheduled_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    policy: &'a AgentDataPolicy,
    now: u64,
    maximum: u64,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<MemoryGcOutcome, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| {
        let future = async move {
            if maximum == 0 {
                return Ok(MemoryGcOutcome::default());
            }
            let now_i64 = signed(now)?;
            let has_projection = has_active_projection_on(db, actor, now_i64).await?;
            let mut ext_refs = LazyExternalRefs::new();
            let mut outcome = MemoryGcOutcome::default();

            // 1. Forgotten memories (`body != ''`).
            let forgotten = memory::Entity::find()
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::Status.eq("forgotten"))
                .filter(memory::Column::Body.ne(""))
                .order_by_asc(memory::Column::UpdatedAtMs)
                .order_by_asc(memory::Column::Id)
                .limit(maximum)
                .all(db)
                .await?;
            if forgotten.len() as u64 == maximum {
                outcome.has_more = true;
            }
            let mut had_forgotten = false;
            for row in forgotten {
                let delta = reclaim_memory_on(
                    db,
                    actor,
                    row,
                    EvictMode::Forgotten,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                if delta != FactQuotaDelta::default() {
                    had_forgotten = true;
                    if delta.memory_records < 0 {
                        outcome.reclaimed_records += (-delta.memory_records) as u64;
                    }
                    outcome.refunded = outcome.refunded.checked_add(delta)?;
                }
            }
            if had_forgotten {
                update_cleared_receipts_on(db, actor).await?;
            }

            // 2. Expired historical revisions (`expires_at_ms <= now`, `body != ''`).
            let expired_revs = find_expired_old_revisions_on(db, actor, now_i64, maximum).await?;
            let mut deferred_pinned_same_ms = false;
            if expired_revs.len() as u64 == maximum {
                outcome.has_more = true;
            }
            for rev in expired_revs {
                let delta = reclaim_revision_on(
                    db,
                    actor,
                    rev,
                    now_i64,
                    has_projection,
                    &mut ext_refs,
                    session_liveness,
                )
                .await?;
                if delta == FactQuotaDelta::default() {
                    deferred_pinned_same_ms = true;
                }
                outcome.refunded = outcome.refunded.checked_add(delta)?;
            }
            let _ = deferred_pinned_same_ms;

            // 3. Idle active memories (`memory_idle_ttl_days > 0`).
            let mut evicted_active = false;
            if policy.memory_idle_ttl_days > 0 {
                let idle =
                    find_idle_active_memories_on(db, actor, policy, now_i64, maximum, None).await?;
                if idle.len() as u64 == maximum {
                    outcome.has_more = true;
                }
                for row in idle {
                    let delta = evict_active_memory_on(
                        db,
                        actor,
                        row,
                        now_i64,
                        has_projection,
                        &mut ext_refs,
                        session_liveness,
                    )
                    .await?;
                    if delta != FactQuotaDelta::default() {
                        evicted_active = true;
                        if delta.memory_records < 0 {
                            outcome.reclaimed_records += (-delta.memory_records) as u64;
                        }
                        outcome.refunded = outcome.refunded.checked_add(delta)?;
                    }
                }
            }
            if evicted_active {
                advance_memory_generation_on(db, actor).await?;
            }

            // 4. Dedicated bounded unpinned-stub physical-deletion pass (independent of `memory_idle_ttl_days`),
            // covering both `forgotten` and `superseded` memory stubs as well as expired revision stubs.
            // Still-pinned stubs are skipped and do NOT set `has_more = true`.
            let (stub_delta, stub_count, stub_more) = reclaim_unpinned_stubs_pass_on(
                db,
                actor,
                now_i64,
                maximum,
                has_projection,
                &mut ext_refs,
                session_liveness,
                None,
            )
            .await?;
            outcome.refunded = outcome.refunded.checked_add(stub_delta)?;
            outcome.cleared_stubs += stub_count;
            outcome.has_more |= stub_more;

            Ok(outcome)
        };
        #[cfg(test)]
        assert!(std::mem::size_of_val(&future) <= 16 * 1024);
        future
    })
}

async fn has_active_projection_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
) -> Result<bool, AgentStoreError> {
    let row = read_projection::Entity::find()
        .select_only()
        .column(read_projection::Column::Id)
        .filter(read_projection::Column::ActorId.eq(actor))
        .filter(read_projection::Column::FirstConsumedAtMs.is_null())
        .filter(read_projection::Column::RevokedAtMs.is_null())
        .filter(read_projection::Column::UnusedUntilMs.gt(now))
        .limit(1)
        .into_tuple::<i64>()
        .one(db)
        .await?;
    Ok(row.is_some())
}

async fn has_live_consumer_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    conversations: Vec<String>,
    calls: Vec<String>,
    session_liveness: &dyn MemorySessionLiveness<C>,
) -> Result<bool, AgentStoreError> {
    for chunk in conversations.chunks(256) {
        if session_liveness
            .any_live_session_on(db, actor, chunk)
            .await?
            || history::Entity::find()
                .select_only()
                .column(history::Column::Id)
                .filter(history::Column::ActorId.eq(actor))
                .filter(history::Column::ConversationId.is_in(chunk.iter().cloned()))
                .filter(history::Column::DeletedAtMs.is_null())
                .filter(history::Column::ExpiresAtMs.gt(now))
                .limit(1)
                .into_tuple::<i64>()
                .one(db)
                .await?
                .is_some()
            || citation::Entity::find()
                .select_only()
                .column(citation::Column::Id)
                .filter(citation::Column::ActorId.eq(actor))
                .filter(citation::Column::AnswerConversationId.is_in(chunk.iter().cloned()))
                .filter(citation::Column::ExpiresAtMs.gt(now))
                .limit(1)
                .into_tuple::<i64>()
                .one(db)
                .await?
                .is_some()
            || model_output::Entity::find()
                .select_only()
                .column(model_output::Column::Id)
                .filter(model_output::Column::ActorId.eq(actor))
                .filter(model_output::Column::ConversationId.is_in(chunk.iter().cloned()))
                .limit(1)
                .into_tuple::<i64>()
                .one(db)
                .await?
                .is_some()
        {
            return Ok(true);
        }
    }
    for chunk in calls.chunks(256) {
        if model_output::Entity::find()
            .select_only()
            .column(model_output::Column::Id)
            .filter(model_output::Column::ActorId.eq(actor))
            .filter(model_output::Column::PhysicalCallId.is_in(chunk.iter().cloned()))
            .limit(1)
            .into_tuple::<i64>()
            .one(db)
            .await?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct PinEnv<'a, C: ConnectionTrait> {
    actor: &'a str,
    now: i64,
    has_projection: bool,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
}

async fn is_pinned_on<C: ConnectionTrait>(
    db: &C,
    env: &PinEnv<'_, C>,
    ext_refs: &mut LazyExternalRefs,
    memory_id: &str,
    only_revision: Option<i64>,
    sources: &[source::Model],
) -> Result<bool, AgentStoreError> {
    if env.has_projection {
        return Ok(true);
    }
    let source_ids: BTreeSet<String> = sources.iter().map(source::Model::source_id).collect();
    if ext_refs
        .get(db, env.actor)
        .await?
        .references_any(memory_id, only_revision, &source_ids)
    {
        return Ok(true);
    }
    let mut use_query = memory_use::Entity::find()
        .select_only()
        .column(memory_use::Column::ProjectionId)
        .filter(memory_use::Column::ActorId.eq(env.actor))
        .filter(memory_use::Column::MemoryId.eq(memory_id));
    if let Some(rev) = only_revision {
        use_query = use_query.filter(memory_use::Column::MemoryRevision.eq(rev));
    }
    let mut projection_ids: BTreeSet<String> = use_query
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect();
    if !source_ids.is_empty() {
        let src_projections = source_use::Entity::find()
            .select_only()
            .column(source_use::Column::ProjectionId)
            .filter(source_use::Column::ActorId.eq(env.actor))
            .filter(source_use::Column::SourceId.is_in(source_ids.iter().cloned()))
            .into_tuple::<String>()
            .all(db)
            .await?;
        projection_ids.extend(src_projections);
    }
    let mut conversations = BTreeSet::new();
    let mut calls = BTreeSet::new();
    let projection_list: Vec<String> = projection_ids.into_iter().collect();
    for chunk in projection_list.chunks(256) {
        let auth_rows = authorization::Entity::find()
            .select_only()
            .column(authorization::Column::ConsumerConversationId)
            .column(authorization::Column::PhysicalCallId)
            .filter(authorization::Column::ActorId.eq(env.actor))
            .filter(authorization::Column::ProjectionId.is_in(chunk.iter().cloned()))
            .into_tuple::<(String, String)>()
            .all(db)
            .await?;
        for (conv, call) in auth_rows {
            conversations.insert(conv);
            calls.insert(call);
        }
    }
    has_live_consumer_on(
        db,
        env.actor,
        env.now,
        conversations.into_iter().collect(),
        calls.into_iter().collect(),
        env.session_liveness,
    )
    .await
}

fn evict_active_memory_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    row: memory::Model,
    now: i64,
    has_projection: bool,
    ext_refs: &'a mut LazyExternalRefs,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<FactQuotaDelta, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| async move {
        let memory_id = row.memory_id.clone();
        let revision_num = row.revision;
        let delta = reclaim_memory_on(
            db,
            actor,
            row,
            EvictMode::IdleOrLru,
            now,
            has_projection,
            ext_refs,
            session_liveness,
        )
        .await?;
        if delta != FactQuotaDelta::default() {
            suppression::revoke_memory_uses_on(db, actor, &memory_id, revision_num, now).await?;
        }
        Ok(delta)
    })
}

#[allow(clippy::too_many_arguments)]
fn reclaim_memory_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    row: memory::Model,
    mode: EvictMode,
    now: i64,
    has_projection: bool,
    ext_refs: &'a mut LazyExternalRefs,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<FactQuotaDelta, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| {
        let future = async move {
            let revisions = revision::Entity::find()
                .filter(revision::Column::ActorId.eq(actor))
                .filter(revision::Column::MemoryId.eq(&row.memory_id))
                .order_by_asc(revision::Column::Revision)
                .all(db)
                .await?;
            let sources = source::Entity::find()
                .filter(source::Column::ActorId.eq(actor))
                .filter(source::Column::MemoryId.eq(&row.memory_id))
                .order_by_asc(source::Column::Id)
                .all(db)
                .await?;
            let env = PinEnv {
                actor,
                now,
                has_projection,
                session_liveness,
            };
            let pinned = is_pinned_on(db, &env, ext_refs, &row.memory_id, None, &sources).await?;

            if pinned && row.body.is_empty() && row.summary.is_empty() {
                return Ok(FactQuotaDelta::default());
            }
            if pinned && !mode.is_forgotten() && revisions.iter().any(|r| now <= r.created_at_ms) {
                return Ok(FactQuotaDelta::default());
            }

            let mut refund = FactQuotaDelta::default();
            if !row.body.is_empty() || !row.summary.is_empty() {
                refund.memory_records -= 1;
                refund.memory_body_bytes -= quota::memory_body(&row)?;
            }

            let mut removed_set = BTreeSet::new();
            removed_set.insert(row.memory_id.clone());
            let index = memory_index::prepare_removal_on(db, actor, removed_set).await?;
            refund = refund.checked_add(index.delta)?;
            memory_index::apply_on(db, index).await?;

            if !pinned {
                for rev in &revisions {
                    if !rev.body.is_empty() || !rev.summary.is_empty() || rev.context.is_some() {
                        refund.memory_body_bytes -= quota::version_body(rev)?;
                    }
                    refund.metadata_bytes -= quota::version_metadata(rev)?;
                }
                for src in &sources {
                    if src.body_cleared_at_ms.is_none() {
                        refund.memory_body_bytes -= i64::from(src.retained_bytes);
                    }
                    refund.metadata_bytes -= quota::source_metadata(src)?;
                }
                refund.metadata_bytes -= quota::memory_metadata(&row)?;

                source::Entity::delete_many()
                    .filter(source::Column::ActorId.eq(actor))
                    .filter(source::Column::MemoryId.eq(&row.memory_id))
                    .exec(db)
                    .await?;
                revision::Entity::delete_many()
                    .filter(revision::Column::ActorId.eq(actor))
                    .filter(revision::Column::MemoryId.eq(&row.memory_id))
                    .exec(db)
                    .await?;
                memory::Entity::delete_many()
                    .filter(memory::Column::Id.eq(row.id))
                    .filter(memory::Column::ActorId.eq(actor))
                    .filter(memory::Column::Revision.eq(row.revision))
                    .exec(db)
                    .await?;
            } else {
                for rev in &revisions {
                    if !rev.body.is_empty() || !rev.summary.is_empty() || rev.context.is_some() {
                        refund.memory_body_bytes -= quota::version_body(rev)?;
                    }
                    if mode.is_forgotten() {
                        // Preserve `expires_at_ms` untouched for forgotten memories (`evidence.rs` / `retained.rs`).
                        revision::Entity::update_many()
                            .col_expr(revision::Column::Summary, Expr::value(""))
                            .col_expr(revision::Column::Body, Expr::value(""))
                            .col_expr(
                                revision::Column::Context,
                                Expr::value(Option::<String>::None),
                            )
                            .filter(revision::Column::Id.eq(rev.id))
                            .filter(revision::Column::ActorId.eq(actor))
                            .exec(db)
                            .await?;
                    } else {
                        let next_expiry = match rev.expires_at_ms {
                            Some(t) if t <= now && t > rev.created_at_ms => t,
                            _ => now,
                        };
                        let next_rev_status = if rev.status == "forgotten" {
                            "forgotten"
                        } else {
                            "superseded"
                        };
                        revision::Entity::update_many()
                            .col_expr(revision::Column::Summary, Expr::value(""))
                            .col_expr(revision::Column::Body, Expr::value(""))
                            .col_expr(
                                revision::Column::Context,
                                Expr::value(Option::<String>::None),
                            )
                            .col_expr(revision::Column::Status, Expr::value(next_rev_status))
                            .col_expr(
                                revision::Column::ExpiresAtMs,
                                Expr::value(Some(next_expiry)),
                            )
                            .filter(revision::Column::Id.eq(rev.id))
                            .filter(revision::Column::ActorId.eq(actor))
                            .exec(db)
                            .await?;
                    }
                }
                for src in &sources {
                    if src.body_cleared_at_ms.is_none() {
                        refund.memory_body_bytes -= i64::from(src.retained_bytes);
                        source::Entity::update_many()
                            .col_expr(source::Column::Body, Expr::value(""))
                            .col_expr(source::Column::BodyClearedAtMs, Expr::value(Some(now)))
                            .filter(source::Column::Id.eq(src.id))
                            .filter(source::Column::ActorId.eq(actor))
                            .filter(source::Column::BodyClearedAtMs.is_null())
                            .exec(db)
                            .await?;
                    }
                }
                let mut head_update = memory::Entity::update_many()
                    .col_expr(memory::Column::Summary, Expr::value(""))
                    .col_expr(memory::Column::Body, Expr::value(""))
                    .col_expr(memory::Column::Context, Expr::value(Option::<String>::None))
                    .filter(memory::Column::Id.eq(row.id))
                    .filter(memory::Column::ActorId.eq(actor));
                if !mode.is_forgotten() {
                    head_update = head_update
                        .col_expr(memory::Column::Status, Expr::value("superseded"))
                        .col_expr(memory::Column::ValidUntilMs, Expr::value(Some(now)));
                }
                head_update.exec(db).await?;
            }
            ext_refs.clear_owner(&row.memory_id, None);
            Ok(refund)
        };
        #[cfg(test)]
        assert!(std::mem::size_of_val(&future) <= 16 * 1024);
        future
    })
}

fn reclaim_revision_on<'a, C: ConnectionTrait + 'a>(
    db: &'a C,
    actor: &'a str,
    rev: revision::Model,
    now: i64,
    has_projection: bool,
    ext_refs: &'a mut LazyExternalRefs,
    session_liveness: &'a dyn MemorySessionLiveness<C>,
) -> Pin<Box<dyn Future<Output = Result<FactQuotaDelta, AgentStoreError>> + Send + 'a>> {
    desk_diagnose_core::future::send_phase(|| {
        let future = async move {
            let sources = source::Entity::find()
                .filter(source::Column::ActorId.eq(actor))
                .filter(source::Column::MemoryId.eq(&rev.memory_id))
                .filter(source::Column::MemoryRevision.eq(rev.revision))
                .order_by_asc(source::Column::Id)
                .all(db)
                .await?;
            let env = PinEnv {
                actor,
                now,
                has_projection,
                session_liveness,
            };
            let pinned = is_pinned_on(
                db,
                &env,
                ext_refs,
                &rev.memory_id,
                Some(rev.revision),
                &sources,
            )
            .await?;
            let rev_forgotten = rev.status == "forgotten";
            if pinned && rev.body.is_empty() && rev.summary.is_empty() && rev.context.is_none() {
                return Ok(FactQuotaDelta::default());
            }
            if pinned && !rev_forgotten && now <= rev.created_at_ms {
                return Ok(FactQuotaDelta::default());
            }
            let mut refund = FactQuotaDelta::default();
            if !rev.body.is_empty() || !rev.summary.is_empty() || rev.context.is_some() {
                refund.memory_body_bytes -= quota::version_body(&rev)?;
            }
            if !pinned {
                for src in &sources {
                    if src.body_cleared_at_ms.is_none() {
                        refund.memory_body_bytes -= i64::from(src.retained_bytes);
                    }
                    refund.metadata_bytes -= quota::source_metadata(src)?;
                }
                refund.metadata_bytes -= quota::version_metadata(&rev)?;
                source::Entity::delete_many()
                    .filter(source::Column::ActorId.eq(actor))
                    .filter(source::Column::MemoryId.eq(&rev.memory_id))
                    .filter(source::Column::MemoryRevision.eq(rev.revision))
                    .exec(db)
                    .await?;
                revision::Entity::delete_many()
                    .filter(revision::Column::Id.eq(rev.id))
                    .filter(revision::Column::ActorId.eq(actor))
                    .exec(db)
                    .await?;
            } else {
                for src in &sources {
                    if src.body_cleared_at_ms.is_none() {
                        refund.memory_body_bytes -= i64::from(src.retained_bytes);
                        source::Entity::update_many()
                            .col_expr(source::Column::Body, Expr::value(""))
                            .col_expr(source::Column::BodyClearedAtMs, Expr::value(Some(now)))
                            .filter(source::Column::Id.eq(src.id))
                            .filter(source::Column::ActorId.eq(actor))
                            .filter(source::Column::BodyClearedAtMs.is_null())
                            .exec(db)
                            .await?;
                    }
                }
                if rev_forgotten {
                    revision::Entity::update_many()
                        .col_expr(revision::Column::Summary, Expr::value(""))
                        .col_expr(revision::Column::Body, Expr::value(""))
                        .col_expr(
                            revision::Column::Context,
                            Expr::value(Option::<String>::None),
                        )
                        .filter(revision::Column::Id.eq(rev.id))
                        .filter(revision::Column::ActorId.eq(actor))
                        .exec(db)
                        .await?;
                } else {
                    let next_expiry = match rev.expires_at_ms {
                        Some(t) if t <= now && t > rev.created_at_ms => t,
                        _ => now,
                    };
                    revision::Entity::update_many()
                        .col_expr(revision::Column::Summary, Expr::value(""))
                        .col_expr(revision::Column::Body, Expr::value(""))
                        .col_expr(
                            revision::Column::Context,
                            Expr::value(Option::<String>::None),
                        )
                        .col_expr(revision::Column::Status, Expr::value("superseded"))
                        .col_expr(
                            revision::Column::ExpiresAtMs,
                            Expr::value(Some(next_expiry)),
                        )
                        .filter(revision::Column::Id.eq(rev.id))
                        .filter(revision::Column::ActorId.eq(actor))
                        .exec(db)
                        .await?;
                }
            }
            ext_refs.clear_owner(&rev.memory_id, Some(rev.revision));
            Ok(refund)
        };
        #[cfg(test)]
        assert!(std::mem::size_of_val(&future) <= 16 * 1024);
        future
    })
}

/// Dedicated bounded physical cleanup pass for unpinned body-cleared stubs (`body == ''`).
/// Runs regardless of `memory_idle_ttl_days == 0`. Still-pinned stubs are skipped without marking `has_more`.
#[allow(clippy::too_many_arguments)]
async fn reclaim_unpinned_stubs_pass_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    maximum: u64,
    has_projection: bool,
    ext_refs: &mut LazyExternalRefs,
    session_liveness: &dyn MemorySessionLiveness<C>,
    mut overflow: Option<&mut FactQuotaOverflow>,
) -> Result<(FactQuotaDelta, u64, bool), AgentStoreError> {
    let mut refund = FactQuotaDelta::default();
    let mut cleared = 0_u64;
    let mut unpinned_removed_mem = 0_u64;

    const MAX_SCAN_BATCHES: usize = 4;
    let mut after_mem_id = 0_i64;
    for _ in 0..MAX_SCAN_BATCHES {
        if overflow.as_ref().is_some_and(|o| o.is_empty()) || unpinned_removed_mem >= maximum {
            break;
        }
        let stub_memories = memory::Entity::find()
            .filter(memory::Column::ActorId.eq(actor))
            .filter(memory::Column::Body.eq(""))
            .filter(memory::Column::Id.gt(after_mem_id))
            .order_by_asc(memory::Column::Id)
            .limit(maximum)
            .all(db)
            .await?;
        let batch_full = stub_memories.len() as u64 == maximum;
        if stub_memories.is_empty() {
            break;
        }
        for row in stub_memories {
            after_mem_id = row.id;
            if overflow.as_ref().is_some_and(|o| o.is_empty()) {
                break;
            }
            let sources = source::Entity::find()
                .filter(source::Column::ActorId.eq(actor))
                .filter(source::Column::MemoryId.eq(&row.memory_id))
                .order_by_asc(source::Column::Id)
                .all(db)
                .await?;
            let env = PinEnv {
                actor,
                now,
                has_projection,
                session_liveness,
            };
            let pinned = is_pinned_on(db, &env, ext_refs, &row.memory_id, None, &sources).await?;
            if pinned {
                continue;
            }
            let mode = if row.status == "forgotten" {
                EvictMode::Forgotten
            } else {
                EvictMode::IdleOrLru
            };
            let delta = reclaim_memory_on(
                db,
                actor,
                row,
                mode,
                now,
                has_projection,
                ext_refs,
                session_liveness,
            )
            .await?;
            if delta != FactQuotaDelta::default() {
                cleared += 1;
                unpinned_removed_mem += 1;
                refund = refund.checked_add(delta)?;
                if let Some(o) = overflow.as_deref_mut() {
                    apply_refund_to_overflow(o, delta);
                }
            }
        }
        if !batch_full {
            break;
        }
    }

    let mut unpinned_removed_rev = 0_u64;
    let mut rev_cursor: Option<(i64, i64)> = None;
    for _ in 0..MAX_SCAN_BATCHES {
        if overflow.as_ref().is_some_and(|o| o.is_empty()) || unpinned_removed_rev >= maximum {
            break;
        }
        let (stub_revs, next_cursor) =
            find_stub_expired_old_revisions_page_on(db, actor, now, maximum, rev_cursor).await?;
        if stub_revs.is_empty() {
            break;
        }
        for rev in stub_revs {
            if overflow.as_ref().is_some_and(|o| o.is_empty()) {
                break;
            }
            let sources = source::Entity::find()
                .filter(source::Column::ActorId.eq(actor))
                .filter(source::Column::MemoryId.eq(&rev.memory_id))
                .filter(source::Column::MemoryRevision.eq(rev.revision))
                .all(db)
                .await?;
            let env = PinEnv {
                actor,
                now,
                has_projection,
                session_liveness,
            };
            let pinned = is_pinned_on(
                db,
                &env,
                ext_refs,
                &rev.memory_id,
                Some(rev.revision),
                &sources,
            )
            .await?;
            if pinned {
                continue;
            }
            let delta = reclaim_revision_on(
                db,
                actor,
                rev,
                now,
                has_projection,
                ext_refs,
                session_liveness,
            )
            .await?;
            if delta != FactQuotaDelta::default() {
                cleared += 1;
                unpinned_removed_rev += 1;
                refund = refund.checked_add(delta)?;
                if let Some(o) = overflow.as_deref_mut() {
                    apply_refund_to_overflow(o, delta);
                }
            }
        }
        let Some(next) = next_cursor else {
            break;
        };
        rev_cursor = Some(next);
    }

    // Only indicate `has_more` when we actually made full-batch progress on unpinned stubs,
    // so permanently/long-pinned stubs never keep `cycle_finished` stuck at false.
    let has_more = unpinned_removed_mem >= maximum || unpinned_removed_rev >= maximum;
    Ok((refund, cleared, has_more))
}

async fn find_expired_old_revisions_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    limit: u64,
) -> Result<Vec<revision::Model>, AgentStoreError> {
    let (rows, _) = find_expired_revisions_filtered_on(db, actor, now, limit, false, None).await?;
    Ok(rows)
}

async fn find_stub_expired_old_revisions_page_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    limit: u64,
    cursor: Option<(i64, i64)>,
) -> Result<(Vec<revision::Model>, Option<(i64, i64)>), AgentStoreError> {
    find_expired_revisions_filtered_on(db, actor, now, limit, true, cursor).await
}

async fn find_expired_revisions_filtered_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    limit: u64,
    empty_body: bool,
    cursor: Option<(i64, i64)>,
) -> Result<(Vec<revision::Model>, Option<(i64, i64)>), AgentStoreError> {
    let over_batch = limit.saturating_mul(2);
    let mut select = revision::Entity::find()
        .filter(revision::Column::ActorId.eq(actor))
        .filter(revision::Column::ExpiresAtMs.is_not_null())
        .filter(revision::Column::ExpiresAtMs.lte(now))
        .filter(if empty_body {
            revision::Column::Body.eq("")
        } else {
            revision::Column::Body.ne("")
        });
    if let Some((last_exp, last_id)) = cursor {
        select = select.filter(
            sea_orm::Condition::any()
                .add(revision::Column::ExpiresAtMs.gt(last_exp))
                .add(
                    sea_orm::Condition::all()
                        .add(revision::Column::ExpiresAtMs.eq(last_exp))
                        .add(revision::Column::Id.gt(last_id)),
                ),
        );
    }
    let rows = select
        .order_by_asc(revision::Column::ExpiresAtMs)
        .order_by_asc(revision::Column::Id)
        .limit(over_batch)
        .all(db)
        .await?;
    if rows.is_empty() {
        return Ok((Vec::new(), None));
    }
    let batch_full = rows.len() as u64 == over_batch;
    let last_scanned_cursor = rows.last().and_then(|r| Some((r.expires_at_ms?, r.id)));
    let mem_ids: BTreeSet<String> = rows.iter().map(|r| r.memory_id.clone()).collect();
    let heads: BTreeMap<String, i64> = memory::Entity::find()
        .select_only()
        .column(memory::Column::MemoryId)
        .column(memory::Column::Revision)
        .filter(memory::Column::ActorId.eq(actor))
        .filter(memory::Column::MemoryId.is_in(mem_ids))
        .into_tuple::<(String, i64)>()
        .all(db)
        .await?
        .into_iter()
        .collect();
    let mut filtered: Vec<revision::Model> = rows
        .into_iter()
        .filter(|r| {
            heads
                .get(&r.memory_id)
                .is_none_or(|head_rev| r.revision < *head_rev)
        })
        .take(limit as usize + 1)
        .collect();
    let has_more_filtered = filtered.len() > limit as usize;
    if has_more_filtered {
        filtered.truncate(limit as usize);
    }
    let next_cursor = if has_more_filtered {
        filtered.last().and_then(|r| Some((r.expires_at_ms?, r.id)))
    } else if batch_full {
        last_scanned_cursor
    } else {
        None
    };
    Ok((filtered, next_cursor))
}

async fn find_idle_active_memories_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    policy: &AgentDataPolicy,
    now: i64,
    limit: u64,
    exclude_memory_id: Option<&str>,
) -> Result<Vec<memory::Model>, AgentStoreError> {
    let ttl_ms = i64::from(policy.memory_idle_ttl_days)
        .checked_mul(86_400_000)
        .ok_or(AgentStoreError::Capacity)?;
    let cutoff = now.saturating_sub(ttl_ms);
    let mut query = memory::Entity::find()
        .filter(memory::Column::ActorId.eq(actor))
        .filter(memory::Column::Status.eq("active"))
        .filter(memory::Column::Body.ne(""))
        .filter(memory::Column::LastAccessedAtMs.lte(cutoff));
    if let Some(exclude_id) = exclude_memory_id {
        query = query.filter(memory::Column::MemoryId.ne(exclude_id));
    }
    Ok(query
        .order_by_asc(memory::Column::LastAccessedAtMs)
        .order_by_asc(memory::Column::MemoryId)
        .limit(limit)
        .all(db)
        .await?)
}

async fn update_cleared_receipts_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
) -> Result<(), AgentStoreError> {
    let uncleared = Query::select()
        .expr(Expr::value(1))
        .from(tombstone::Entity)
        .inner_join(
            memory::Entity,
            Condition::all()
                .add(
                    Expr::col((tombstone::Entity, tombstone::Column::ActorId))
                        .equals((memory::Entity, memory::Column::ActorId)),
                )
                .add(
                    Expr::col((tombstone::Entity, tombstone::Column::MemoryId))
                        .equals((memory::Entity, memory::Column::MemoryId)),
                )
                .into_condition(),
        )
        .and_where(ExprTrait::eq(
            Expr::col((tombstone::Entity, tombstone::Column::ActorId)),
            actor,
        ))
        .and_where(
            Expr::col((tombstone::Entity, tombstone::Column::OperationId)).equals((
                control_receipt::Entity,
                control_receipt::Column::OperationId,
            )),
        )
        .and_where(ExprTrait::ne(
            Expr::col((memory::Entity, memory::Column::Body)),
            "",
        ))
        .take();
    control_receipt::Entity::update_many()
        .col_expr(control_receipt::Column::CleanupPending, Expr::value(false))
        .filter(control_receipt::Column::ActorId.eq(actor))
        .filter(control_receipt::Column::CleanupPending.eq(true))
        .filter(Expr::exists(uncleared).not())
        .exec(db)
        .await?;
    Ok(())
}

async fn advance_memory_generation_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
) -> Result<(), AgentStoreError> {
    let state = crate::runtime_on(db, actor).await?;
    let next_gen = increment(state.memory_state_generation)?;
    let next_rev = increment(state.revision)?;
    let mut update = runtime::Entity::update_many()
        .col_expr(
            runtime::Column::MemoryStateGeneration,
            Expr::value(next_gen),
        )
        .col_expr(runtime::Column::Revision, Expr::value(next_rev))
        .filter(runtime::Column::Id.eq(state.id))
        .filter(runtime::Column::ActorId.eq(actor))
        .filter(runtime::Column::Revision.eq(state.revision))
        .filter(runtime::Column::MemoryStateGeneration.eq(state.memory_state_generation))
        .filter(runtime::Column::ControlGeneration.eq(state.control_generation))
        .filter(runtime::Column::LearningCutoffInputSeq.eq(state.learning_cutoff_input_seq))
        .filter(runtime::Column::SettingsRevisionSeen.eq(state.settings_revision_seen));
    update = match &state.settings_instance_id {
        Some(instance) => update.filter(runtime::Column::SettingsInstanceId.eq(instance)),
        None => update.filter(runtime::Column::SettingsInstanceId.is_null()),
    };
    if update.exec(db).await?.rows_affected != 1 {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(())
}

fn apply_refund_to_overflow(overflow: &mut FactQuotaOverflow, refund: FactQuotaDelta) {
    if refund.memory_records < 0 {
        overflow.memory_records = std::cmp::Ord::max(
            overflow
                .memory_records
                .saturating_add(refund.memory_records),
            0,
        );
    }
    if refund.memory_body_bytes < 0 {
        overflow.memory_body_bytes = std::cmp::Ord::max(
            overflow
                .memory_body_bytes
                .saturating_add(refund.memory_body_bytes),
            0,
        );
    }
    if refund.term_records < 0 {
        overflow.term_records =
            std::cmp::Ord::max(overflow.term_records.saturating_add(refund.term_records), 0);
    }
    if refund.metadata_bytes < 0 {
        overflow.metadata_bytes = std::cmp::Ord::max(
            overflow
                .metadata_bytes
                .saturating_add(refund.metadata_bytes),
            0,
        );
    }
}
