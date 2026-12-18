//! Synchronous storage of model-authored memories. The host owns admission and the transaction.

use crate::entity::{
    agent_memory as memory, agent_memory_commit as receipt, agent_memory_revision as revision,
    agent_memory_source as source, agent_origin as origin, agent_runtime as runtime,
};
use crate::{AgentStoreError, increment, memory_index, memory_quota as quota, signed, unsigned};
use desk_agent_protocol::ai_agent::{memory::*, source::*, user_instructions::AgentDataPolicy};
use desk_diagnose_core::{
    ai_agent::{
        memory_control::KnownMemorySource,
        memory_evidence::{MemoryEvidenceRetentionProof, MemoryEvidenceSnapshot},
    },
    native_ids::{self, Kind},
};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseBackend, DbErr,
    EntityTrait, PaginatorTrait, QueryFilter, QuerySelect, SqlErr, sea_query::Expr,
};

pub mod receipts;
pub mod sources;

pub fn source_matches_device(
    origin: &origin::Model,
    target: &str,
    personal_root: Option<&str>,
) -> bool {
    target.is_empty()
        || origin.device_ref == target
        || (origin.device_ref.is_empty()
            && origin.kind == "input"
            && personal_root == Some(origin.conversation_id.as_str()))
}

/// A retained fact can be scoped to a device while its original owner message
/// came from a personal conversation. Keep that message's provenance intact.
pub async fn retained_source_matches_device_on<C: ConnectionTrait>(
    db: &C,
    row: &source::Model,
    origin: &origin::Model,
    target: &str,
    personal_root: Option<&str>,
) -> Result<bool, AgentStoreError> {
    if personal_root.is_none() || target.is_empty() {
        return Ok(source_matches_device(origin, target, personal_root));
    }
    let fact = memory::Entity::find()
        .filter(memory::Column::ActorId.eq(&row.actor_id))
        .filter(memory::Column::MemoryId.eq(&row.memory_id))
        .filter(memory::Column::Status.ne("forgotten"))
        .one(db)
        .await?;
    Ok(fact.is_some_and(|fact| {
        if fact.device_ref.is_empty() {
            fact.scope_key == "personal" && source_matches_device(origin, target, personal_root)
        } else {
            fact.device_ref == target
                && fact.scope_key == format!("device:{target}")
                && (origin.device_ref.is_empty() || origin.device_ref == target)
        }
    }))
}

/// Native rows and policy already admitted by the host, never model-provided evidence.
pub struct MemoryWriteSource {
    pub origin: origin::Model,
    pub policy: SourceUsePolicy,
    pub body: String,
    pub known: Vec<KnownMemorySource>,
    pub device: Option<AgentSourceDevice>,
    pub role: SourceRefRole,
}

pub struct MemoryWrite<'a, C: ConnectionTrait> {
    pub actor: &'a str,
    pub device: &'a str,
    pub instance: Option<&'a str>,
    pub producer_call: &'a str,
    pub tool_call: &'a str,
    pub request_sha256: &'a str,
    pub request: &'a MemoryWriteRequest,
    pub accepted_input_seq: u64,
    pub runtime: &'a runtime::Model,
    pub sources: Vec<MemoryWriteSource>,
    pub production_policy: &'a SourceUsePolicy,
    pub policy: &'a AgentDataPolicy,
    pub session_liveness: &'a dyn crate::memory_gc::MemorySessionLiveness<C>,
    pub now: u64,
}

pub fn commit_id(actor: &str, call: &str, tool: &str) -> String {
    native_ids::stable(
        Kind::AgentReadAuthorization,
        &("memory-write", actor, call, tool),
    )
}

pub async fn replay_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    call: &str,
    tool: &str,
    request: &str,
) -> Result<Option<MemoryWriteResult>, AgentStoreError> {
    let Some(row) = receipt::Entity::find()
        .filter(receipt::Column::ActorId.eq(actor))
        .filter(receipt::Column::CommitId.eq(commit_id(actor, call, tool)))
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    if row.request_sha256 != request || row.source_call_id != call {
        return Err(AgentStoreError::Invalid(
            "memory write replay arguments changed",
        ));
    }
    serde_json::from_str(&row.result_json)
        .map(Some)
        .map_err(|_| AgentStoreError::Inaccessible)
}

/// Called only after the host has completed its final native/source admission reads.
/// Policy of a draft evidenced only by the owner's own input, or `None` when any source
/// is something else. Each `(origin kind, policy)` is an already loaded source row.
pub fn owner_input_policy<'a>(
    sources: impl Iterator<Item = (&'a str, &'a SourceUsePolicy)>,
) -> Result<Option<SourceUsePolicy>, &'static str> {
    let mut policies = Vec::new();
    for (kind, policy) in sources {
        if kind != "input" || policy.class != SourcePolicyClass::UserText {
            return Ok(None);
        }
        policies.push(policy.clone());
    }
    let Some(first) = policies.first() else {
        return Ok(None);
    };
    desk_diagnose_core::ai_agent::source::derive_visible_text_policy(
        &policies,
        first.policy_revision,
    )
    .map(Some)
}

pub async fn apply_on<C: ConnectionTrait>(
    db: &C,
    write: MemoryWrite<'_, C>,
) -> Result<MemoryWriteResult, AgentStoreError> {
    let Some(primary) = write
        .sources
        .iter()
        .find(|s| s.role == SourceRefRole::Evidence)
    else {
        return Ok(result(
            MemoryWriteOutcome::Skipped,
            "source_unavailable",
            None,
        ));
    };
    let draft = write.request.draft().ok_or(AgentStoreError::Inaccessible)?;
    let old = match write.request {
        MemoryWriteRequest::Update {
            memory_id,
            expected_revision,
            ..
        } => {
            let row = memory::Entity::find()
                .filter(memory::Column::ActorId.eq(write.actor))
                .filter(memory::Column::MemoryId.eq(memory_id))
                .one(db)
                .await?;
            let Some(row) = row
                .filter(|row| row.revision == *expected_revision as i64 && row.status == "active")
            else {
                return Ok(result(
                    MemoryWriteOutcome::Conflict,
                    "revision_conflict",
                    None,
                ));
            };
            Some(row)
        }
        MemoryWriteRequest::Remember { .. } => None,
        MemoryWriteRequest::Forget { .. } => return Err(AgentStoreError::Inaccessible),
    };
    let (scope_key, device) = match draft.scope {
        MemoryWriteScope::Personal => ("personal".to_owned(), ""),
        MemoryWriteScope::CurrentDevice => (format!("device:{}", write.device), write.device),
    };
    if old
        .as_ref()
        .is_some_and(|row| row.scope_key != scope_key || row.device_ref != device)
    {
        return Ok(result(MemoryWriteOutcome::Rejected, "scope_changed", None));
    }
    let normalized_summary = desk_diagnose_core::ai_agent::memory_content::validate_summary(
        &draft.summary,
        write.policy.limits.memory.summary_bytes as usize,
    )
    .map_err(AgentStoreError::Invalid)?;
    let mut dup_query = memory::Entity::find()
        .select_only()
        .column(memory::Column::Id)
        .filter(memory::Column::ActorId.eq(write.actor))
        .filter(memory::Column::ScopeKey.eq(&scope_key))
        .filter(memory::Column::Summary.eq(&normalized_summary))
        .filter(memory::Column::Status.eq("active"))
        .filter(memory::Column::Body.ne(""));
    if let Some(previous) = &old {
        dup_query = dup_query.filter(memory::Column::MemoryId.ne(&previous.memory_id));
    }
    if dup_query
        .limit(1)
        .into_tuple::<i64>()
        .one(db)
        .await?
        .is_some()
    {
        return Ok(result(
            MemoryWriteOutcome::Conflict,
            "duplicate_summary",
            None,
        ));
    }
    let now = signed(write.now)?;
    let mut total_reclaim = quota::FactQuotaDelta::default();
    if let Some(previous) = &old {
        total_reclaim = crate::memory_gc::reclaim_expired_revisions_for_fact_on(
            db,
            write.actor,
            &previous.memory_id,
            write.now,
            write.session_liveness,
        )
        .await?;
        let count = revision::Entity::find()
            .filter(revision::Column::ActorId.eq(write.actor))
            .filter(revision::Column::MemoryId.eq(&previous.memory_id))
            .filter(revision::Column::Body.ne(""))
            .filter(
                sea_orm::sea_query::Condition::any()
                    .add(revision::Column::ExpiresAtMs.is_null())
                    .add(revision::Column::ExpiresAtMs.gt(now)),
            )
            .count(db)
            .await?;
        if count >= u64::from(write.policy.max_memory_revisions_per_fact) {
            if total_reclaim != quota::FactQuotaDelta::default() {
                quota::apply_on(db, write.actor, total_reclaim, write.policy).await?;
            }
            return Ok(result(
                MemoryWriteOutcome::Rejected,
                "memory_revision_limit",
                None,
            ));
        }
    }
    let id = old
        .as_ref()
        .map(|row| row.memory_id.clone())
        .unwrap_or_else(|| {
            native_ids::stable(
                Kind::Memory,
                &(write.actor, write.producer_call, write.tool_call),
            )
        });
    let generation = increment(write.runtime.memory_state_generation)?;
    let number = old.as_ref().map_or(Ok(1), |row| increment(row.revision))?;
    let next = memory::Model {
        id: old.as_ref().map_or(0, |row| row.id),
        memory_id: id.clone(),
        actor_id: write.actor.into(),
        scope_key,
        device_ref: device.into(),
        summary: normalized_summary,
        body: draft.content.clone(),
        context: draft.context.clone(),
        revision: number,
        state_generation: generation,
        status: "active".into(),
        accepted_input_seq: signed(write.accepted_input_seq)?,
        observed_at_ms: primary.origin.created_at_ms,
        updated_at_ms: now,
        last_accessed_at_ms: old
            .as_ref()
            .map_or(now, |row| row.last_accessed_at_ms.max(now)),
        valid_from_ms: primary.origin.created_at_ms,
        valid_until_ms: None,
    };
    let logical = commit_id(write.actor, write.producer_call, write.tool_call);
    let version = revision::Model {
        id: 0,
        memory_id: id.clone(),
        revision: number,
        state_generation: generation,
        actor_id: write.actor.into(),
        producer_call_id: write.producer_call.into(),
        tool_call_id: write.tool_call.into(),
        logical_mutation_id: logical.clone(),
        write_outcome: "applied".into(),
        summary: next.summary.clone(),
        body: next.body.clone(),
        context: next.context.clone(),
        status: "active".into(),
        accepted_input_seq: next.accepted_input_seq,
        dependencies_json: "[]".into(),
        created_at_ms: now,
        expires_at_ms: None,
    };
    let mut sources = Vec::new();
    for input in &write.sources {
        let policy = desk_diagnose_core::ai_agent::source::derive_visible_text_policy(
            &[input.policy.clone(), write.production_policy.clone()],
            input.policy.policy_revision,
        )
        .map_err(AgentStoreError::Invalid)?;
        let kind = match input.origin.kind.as_str() {
            "input" => AgentSourceKind::Input,
            "receipt" => AgentSourceKind::Receipt,
            "native_status" => AgentSourceKind::NativeStatus,
            "agent_message" => AgentSourceKind::AgentMessage,
            _ => return Err(AgentStoreError::Inaccessible),
        };
        let forget_sources = input
            .known
            .iter()
            .filter(|source| source.origin_id == input.origin.id)
            .cloned()
            .collect::<Vec<_>>();
        let proof = MemoryEvidenceRetentionProof::from_snapshot(&MemoryEvidenceSnapshot {
            actor_id: write.actor,
            memory_id: &id,
            memory_revision: unsigned(number)?,
            memory_accepted_input_seq: unsigned(next.accepted_input_seq)?,
            role: input.role,
            body: &input.body,
            origin_id: input.origin.id,
            origin_kind: kind,
            origin_deletion_generation: unsigned(input.origin.deletion_generation)?,
            origin_accepted_input_seq: unsigned(input.origin.accepted_input_seq)?,
            recorded_at_unix_ms: unsigned(input.origin.created_at_ms)?,
            statement_timezone: &input.origin.statement_timezone,
            origin_policy: &input.policy,
            evidence_policy: &policy,
            known_sources: &input.known,
            forget_sources: &forget_sources,
            production_dependencies: &[],
            retained_origins: &[],
        })
        .map_err(AgentStoreError::Invalid)?;
        sources.push(source::Model {
            id: 0,
            memory_id: id.clone(),
            memory_revision: number,
            actor_id: write.actor.into(),
            origin_id: input.origin.id,
            role: match input.role {
                SourceRefRole::Evidence => "evidence",
                SourceRefRole::Background => "background",
                SourceRefRole::PreviousMemory => "previous_memory",
            }
            .into(),
            body: input.body.clone(),
            retained_bytes: i32::try_from(input.body.len())
                .map_err(|_| AgentStoreError::Capacity)?,
            body_cleared_at_ms: None,
            dependencies_json: "[]".into(),
            known_sources_json: json(&input.known)?,
            forget_sources_json: json(&forget_sources)?,
            retention_proof_json: json(&proof)?,
            policy_json: json(&policy)?,
            source_device_json: input.device.as_ref().map(json).transpose()?,
            observed_at_ms: input.origin.created_at_ms,
            statement_timezone: input.origin.statement_timezone.clone(),
            revoked_at_ms: None,
            expires_at_ms: proof.hard_expires_at_unix_ms.map(signed).transpose()?,
        });
    }
    let text = format!(
        "{}\n{}\n{}",
        next.summary,
        next.body,
        next.context.as_deref().unwrap_or("")
    );
    let index = memory_index::prepare_on(
        db,
        memory_index::MemoryIndexInput {
            next: &next,
            removed: old.iter().map(|row| row.memory_id.clone()).collect(),
            text: &text,
            origin: &primary.origin,
            policy: write.policy,
            body_expiry: write
                .production_policy
                .content_hard_expires_at_unix_ms
                .map(signed)
                .transpose()?,
        },
    )
    .await?;
    let mut delta = index.delta;
    delta.memory_records = i64::from(old.is_none());
    delta.memory_body_bytes += quota::memory_body(&next)? + quota::version_body(&version)?
        - old
            .as_ref()
            .map(quota::memory_body)
            .transpose()?
            .unwrap_or(0);
    delta.metadata_bytes += quota::version_metadata(&version)?
        + if old.is_none() {
            quota::memory_metadata(&next)?
        } else {
            0
        };
    for row in &sources {
        delta.memory_body_bytes += i64::from(row.retained_bytes);
        delta.metadata_bytes += quota::source_metadata(row)?;
    }
    let value = result(
        MemoryWriteOutcome::Applied,
        "committed",
        Some(MemoryWritten {
            memory_id: id.clone(),
            revision: unsigned(number)?,
        }),
    );
    let result_json = json(&value)?;
    let commit = receipt::Model {
        id: 0,
        commit_id: logical,
        actor_id: write.actor.into(),
        instance_id: write.instance.map(str::to_owned),
        source_call_id: write.producer_call.into(),
        request_sha256: write.request_sha256.into(),
        memory_state_generation: generation,
        result_json,
        created_at_ms: now,
        expires_at_ms: signed(
            write
                .now
                .checked_add(u64::from(write.policy.history_retention_days) * 86_400_000)
                .ok_or(AgentStoreError::Capacity)?,
        )?,
    };
    delta.metadata_bytes += receipts::metadata_bytes(&commit)?;
    let overflow = quota::overflow_on(db, write.actor, total_reclaim, delta, write.policy).await?;
    if !overflow.is_empty() {
        let write_reclaim = crate::memory_gc::reclaim_for_write_on(
            db,
            write.actor,
            old.as_ref().map(|row| row.memory_id.as_str()),
            overflow,
            write.policy,
            write.now,
            write.session_liveness,
        )
        .await?;
        total_reclaim = total_reclaim.checked_add(write_reclaim)?;
    }
    if let Some(old) = &old {
        let mut active: memory::ActiveModel = next.clone().into();
        active = active.reset_all();
        active.id = ActiveValue::NotSet;
        let changed = memory::Entity::update_many()
            .set(active)
            .filter(memory::Column::Id.eq(old.id))
            .filter(memory::Column::ActorId.eq(write.actor))
            .filter(memory::Column::Revision.eq(old.revision))
            .exec(db)
            .await?;
        if changed.rows_affected != 1 {
            return Err(AgentStoreError::Inaccessible);
        }
        let expiry = write
            .now
            .checked_add(u64::from(write.policy.old_memory_revision_days) * 86_400_000)
            .ok_or(AgentStoreError::Capacity)?;
        revision::Entity::update_many()
            .col_expr(revision::Column::ExpiresAtMs, Expr::value(signed(expiry)?))
            .filter(revision::Column::ActorId.eq(write.actor))
            .filter(revision::Column::MemoryId.eq(&id))
            .filter(revision::Column::Revision.eq(old.revision))
            .exec(db)
            .await?;
    } else {
        let mut active: memory::ActiveModel = next.clone().into();
        active.id = ActiveValue::NotSet;
        active.insert(db).await?;
    }
    let mut active: revision::ActiveModel = version.into();
    active.id = ActiveValue::NotSet;
    active.insert(db).await?;
    for row in sources {
        let mut active: source::ActiveModel = row.into();
        active.id = ActiveValue::NotSet;
        active.insert(db).await?;
    }
    memory_index::apply_on(db, index).await?;
    let changed = runtime::Entity::update_many()
        .col_expr(
            runtime::Column::MemoryStateGeneration,
            Expr::value(generation),
        )
        .col_expr(
            runtime::Column::Revision,
            Expr::value(increment(write.runtime.revision)?),
        )
        .filter(runtime::Column::ActorId.eq(write.actor))
        .filter(runtime::Column::Revision.eq(write.runtime.revision))
        .filter(runtime::Column::ControlGeneration.eq(write.runtime.control_generation))
        .filter(runtime::Column::LearningCutoffInputSeq.eq(write.runtime.learning_cutoff_input_seq))
        .exec(db)
        .await?;
    if changed.rows_affected != 1 {
        return Err(AgentStoreError::Inaccessible);
    }
    let mut active: receipt::ActiveModel = commit.into();
    active.id = ActiveValue::NotSet;
    active.insert(db).await?;
    quota::apply_after_reclaim_on(db, write.actor, total_reclaim, delta, write.policy).await?;
    Ok(value)
}

pub fn result(
    outcome: MemoryWriteOutcome,
    reason: &str,
    memory: Option<MemoryWritten>,
) -> MemoryWriteResult {
    MemoryWriteResult {
        outcome,
        memory,
        reason: Some(reason.into()),
        control_receipt: None,
    }
}

/// Identifies a unique constraint violation specifically targeting
/// `uq_agent_memory_active_summary` after a transaction rollback.
pub fn is_duplicate_summary_db_error(backend: DatabaseBackend, error: &DbErr) -> bool {
    let message = error.to_string();
    let is_unique = matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)));
    match backend {
        DatabaseBackend::Postgres => {
            (is_unique
                || message.contains("23505")
                || message.contains("duplicate key value violates unique constraint"))
                && message.contains("uq_agent_memory_active_summary")
        }
        DatabaseBackend::Sqlite => {
            (is_unique || message.contains("2067") || message.contains("UNIQUE constraint failed"))
                && message
                    .contains("agent_memory.actor_id, agent_memory.scope_key, agent_memory.summary")
        }
        _ => false,
    }
}

/// Monotonically advances `last_accessed_at_ms` only for memories that were
/// actually returned to the model by an active read operation.
pub async fn touch_last_accessed_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    memory_ids: &[String],
    now: u64,
) -> Result<(), AgentStoreError> {
    if memory_ids.is_empty() {
        return Ok(());
    }
    let now_i64 = signed(now)?;
    let ordered_ids: Vec<String> = memory_ids
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if db.get_database_backend() == DatabaseBackend::Postgres {
        use sea_orm::{QueryOrder, QuerySelect};
        for chunk in ordered_ids.chunks(256) {
            let locked_ids = memory::Entity::find()
                .select_only()
                .column(memory::Column::MemoryId)
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::MemoryId.is_in(chunk.iter().cloned()))
                .filter(memory::Column::LastAccessedAtMs.lt(now_i64))
                .order_by_asc(memory::Column::ActorId)
                .order_by_asc(memory::Column::MemoryId)
                .lock_exclusive()
                .into_tuple::<String>()
                .all(db)
                .await?;
            if locked_ids.is_empty() {
                continue;
            }
            memory::Entity::update_many()
                .col_expr(memory::Column::LastAccessedAtMs, Expr::value(now_i64))
                .filter(memory::Column::ActorId.eq(actor))
                .filter(memory::Column::MemoryId.is_in(locked_ids))
                .filter(memory::Column::LastAccessedAtMs.lt(now_i64))
                .exec(db)
                .await?;
        }
        return Ok(());
    }
    for chunk in ordered_ids.chunks(256) {
        memory::Entity::update_many()
            .col_expr(memory::Column::LastAccessedAtMs, Expr::value(now_i64))
            .filter(memory::Column::ActorId.eq(actor))
            .filter(memory::Column::MemoryId.is_in(chunk.iter().cloned()))
            .filter(memory::Column::LastAccessedAtMs.lt(now_i64))
            .exec(db)
            .await?;
    }
    Ok(())
}
fn json<T: serde::Serialize>(value: &T) -> Result<String, AgentStoreError> {
    serde_json::to_string(value).map_err(|_| AgentStoreError::Inaccessible)
}

#[cfg(test)]
mod owner_input_policy_tests {
    use super::*;
    use desk_diagnose_core::ai_agent::source::owner_text_policy;

    #[test]
    fn only_owner_input_evidence_supplies_a_policy() {
        let owner = owner_text_policy(3, false);
        let policy = owner_input_policy([("input", &owner)].into_iter())
            .unwrap()
            .unwrap();
        assert!(desk_diagnose_core::ai_agent::memory_evidence::retained_text_policy(&policy));
        assert_eq!(policy.policy_revision, 3);

        // Agent text citing mixed sources stays under the whole-context rule.
        assert_eq!(
            owner_input_policy([("input", &owner), ("agent_message", &owner)].into_iter()),
            Ok(None)
        );
        assert_eq!(owner_input_policy(std::iter::empty()), Ok(None));
        let mut device = owner.clone();
        device.class = SourcePolicyClass::StructuredObservation;
        assert_eq!(
            owner_input_policy([("input", &device)].into_iter()),
            Ok(None)
        );
    }

    #[tokio::test]
    async fn duplicate_summary_error_detector_matches_pg_and_sqlite_targets_strictly() {
        use sea_orm::{Database, Schema};

        let pg_hit = DbErr::Custom(
            "error returned from database: duplicate key value violates unique constraint \"uq_agent_memory_active_summary\"".into(),
        );
        assert!(is_duplicate_summary_db_error(
            DatabaseBackend::Postgres,
            &pg_hit
        ));
        assert!(!is_duplicate_summary_db_error(
            DatabaseBackend::Sqlite,
            &pg_hit
        ));

        let pg_other = DbErr::Custom(
            "error returned from database: duplicate key value violates unique constraint \"uq_agent_memory_commit\"".into(),
        );
        assert!(!is_duplicate_summary_db_error(
            DatabaseBackend::Postgres,
            &pg_other
        ));

        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
            DatabaseBackend::Sqlite,
        )))
        .sync(&db)
        .await
        .unwrap();
        db.execute_unprepared(
            "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_active_summary ON agent_memory (actor_id, scope_key, summary) WHERE status = 'active' AND body != ''",
        )
        .await
        .unwrap();
        let insert_stmt = "INSERT INTO agent_memory (memory_id, actor_id, scope_key, device_ref, summary, body, context, revision, state_generation, status, accepted_input_seq, observed_at_ms, updated_at_ms, last_accessed_at_ms, valid_from_ms, valid_until_ms) VALUES ('m1', 'actor-1', 'personal', '', 'same-summary', 'body-1', NULL, 1, 1, 'active', 1, 100, 100, 100, 100, NULL)";
        db.execute_unprepared(insert_stmt).await.unwrap();
        let dup_err = db
            .execute_unprepared(
                "INSERT INTO agent_memory (memory_id, actor_id, scope_key, device_ref, summary, body, context, revision, state_generation, status, accepted_input_seq, observed_at_ms, updated_at_ms, last_accessed_at_ms, valid_from_ms, valid_until_ms) VALUES ('m2', 'actor-1', 'personal', '', 'same-summary', 'body-2', NULL, 1, 2, 'active', 2, 100, 100, 100, 100, NULL)",
            )
            .await
            .unwrap_err();
        assert!(
            is_duplicate_summary_db_error(DatabaseBackend::Sqlite, &dup_err),
            "{dup_err}"
        );

        let unrelated_err = db
            .execute_unprepared(
                "INSERT INTO agent_memory (memory_id, actor_id, scope_key, device_ref, summary, body, context, revision, state_generation, status, accepted_input_seq, observed_at_ms, updated_at_ms, last_accessed_at_ms, valid_from_ms, valid_until_ms) VALUES ('m1', 'actor-2', 'personal', '', 'other-summary', 'body-2', NULL, 1, 2, 'active', 2, 100, 100, 100, 100, NULL)",
            )
            .await
            .unwrap_err();
        assert!(
            !is_duplicate_summary_db_error(DatabaseBackend::Sqlite, &unrelated_err),
            "{unrelated_err}"
        );
    }

    #[tokio::test]
    async fn touch_last_accessed_on_deduplicates_unsorted_ids_and_is_monotonic() {
        use sea_orm::{Database, Schema};

        let db = Database::connect("sqlite::memory:").await.unwrap();
        crate::entity::register_schema(sea_orm::SchemaBuilder::new(Schema::new(
            DatabaseBackend::Sqlite,
        )))
        .sync(&db)
        .await
        .unwrap();
        for (id, summary, last_ts) in [("m1", "s1", 100), ("m2", "s2", 120), ("m3", "s3", 180)] {
            db.execute_unprepared(&format!(
                "INSERT INTO agent_memory (memory_id, actor_id, scope_key, device_ref, summary, body, context, revision, state_generation, status, accepted_input_seq, observed_at_ms, updated_at_ms, last_accessed_at_ms, valid_from_ms, valid_until_ms) VALUES ('{id}', 'actor-1', 'personal', '', '{summary}', 'body-{id}', NULL, 1, 1, 'active', 1, 100, 100, {last_ts}, 100, NULL)"
            ))
            .await
            .unwrap();
        }
        // Unsorted + duplicate IDs advance everything below 200 to 200.
        touch_last_accessed_on(
            &db,
            "actor-1",
            &[
                "m3".to_string(),
                "m1".to_string(),
                "m3".to_string(),
                "m2".to_string(),
            ],
            200,
        )
        .await
        .unwrap();
        // An older timestamp must never move last_accessed_at_ms backwards.
        touch_last_accessed_on(&db, "actor-1", &["m2".to_string(), "m1".to_string()], 150)
            .await
            .unwrap();
        for id in ["m1", "m2", "m3"] {
            let row = memory::Entity::find()
                .filter(memory::Column::ActorId.eq("actor-1"))
                .filter(memory::Column::MemoryId.eq(id))
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.last_accessed_at_ms, 200);
        }
    }
}
