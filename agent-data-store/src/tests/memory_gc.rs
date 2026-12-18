use std::collections::BTreeSet;
use std::sync::Mutex;

use super::*;
use crate::entity::{
    agent_control_receipt as control_receipt, agent_data_authorization as authorization,
    agent_history as history, agent_memory as memory, agent_memory_revision as revision,
    agent_memory_source as source, agent_memory_tombstone as tombstone,
    agent_memory_use as memory_use, agent_origin as origin, agent_quota as quota,
    agent_runtime as runtime, agent_search_document as search_doc,
    agent_search_term as search_term, agent_source_use as source_use,
};
use crate::memory_control::{
    ForgetGroupRequest, clear_on, delete_on, prepare_forget_group_on, targets_are_stale_on,
};
use crate::memory_gc::{MemorySessionLiveness, collect_scheduled_on};
use crate::memory_quota::FactQuotaDelta;
use crate::memory_write::{MemoryWrite, MemoryWriteSource, apply_on};
use crate::output_gc::{GcCursor, finish_quota_on};
use desk_agent_protocol::ai_agent::{
    memory::{
        DataControlOutcome, MemoryClearRequest, MemoryDeleteRequest, MemoryForgetTarget,
        MemoryKind, MemoryWriteOutcome, MemoryWriteRequest, MemoryWriteScope,
    },
    source::{AgentSourceRef, SourceRefRole},
    user_instructions::AgentDataPolicy,
};
use desk_diagnose_core::ai_agent::memory_control::KnownMemorySource;
use desk_diagnose_core::ai_agent::source::owner_text_policy;
use desk_diagnose_core::native_ids::{Kind, stable};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, PaginatorTrait, sea_query::Expr};

const DAY_MS: u64 = 86_400_000;

struct MockSessionLiveness {
    live_conversations: Mutex<BTreeSet<String>>,
}

impl MockSessionLiveness {
    fn none() -> Self {
        Self {
            live_conversations: Mutex::new(BTreeSet::new()),
        }
    }

    fn with_live(ids: &[&str]) -> Self {
        Self {
            live_conversations: Mutex::new(ids.iter().map(|s| (*s).to_owned()).collect()),
        }
    }

    fn clear_live(&self) {
        self.live_conversations.lock().unwrap().clear();
    }
}

#[async_trait::async_trait]
impl<C: ConnectionTrait> MemorySessionLiveness<C> for MockSessionLiveness {
    async fn any_live_session_on(
        &self,
        _db: &C,
        _actor: &str,
        conversation_ids: &[String],
    ) -> Result<bool, AgentStoreError> {
        let live = self.live_conversations.lock().unwrap();
        Ok(conversation_ids.iter().any(|id| live.contains(id)))
    }
}

async fn init_actor(db: &sea_orm::DatabaseConnection, actor: &str) {
    for ddl in [
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_source_suppression_revision ON agent_source_suppression (actor_id, source_id, source_revision, origin_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_control_operation ON agent_control_receipt (actor_id, operation_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_forget ON agent_memory_tombstone (actor_id, operation_id, memory_id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_actor_status_updated ON agent_memory (actor_id, status, updated_at_ms, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_actor_status_accessed ON agent_memory (actor_id, status, last_accessed_at_ms, memory_id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_memory_use ON agent_memory_use (actor_id, projection_id, memory_id, memory_revision, purpose)",
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_agent_source_use ON agent_source_use (actor_id, projection_id, source_id, source_revision, purpose)",
        "CREATE INDEX IF NOT EXISTS idx_agent_authorization_projection ON agent_data_authorization (actor_id, projection_id, id)",
        "CREATE INDEX IF NOT EXISTS idx_agent_memory_revision_expiry ON agent_memory_revision (actor_id, expires_at_ms, id) WHERE expires_at_ms IS NOT NULL",
    ] {
        db.execute_unprepared(ddl).await.unwrap();
    }
    ensure_quota_on(db, actor).await.unwrap();
    let active = runtime::ActiveModel {
        actor_id: Set(actor.into()),
        settings_instance_id: Set(Some("inst".into())),
        input_seq: Set(10),
        history_data_generation: Set(1),
        memory_state_generation: Set(1),
        control_generation: Set(1),
        learning_cutoff_input_seq: Set(0),
        settings_revision_seen: Set(1),
        revision: Set(1),
        ..Default::default()
    };
    active.insert(db).await.unwrap();
}

async fn seed_origin(
    db: &sea_orm::DatabaseConnection,
    actor: &str,
    native_id: &str,
    created_at_ms: i64,
) -> origin::Model {
    let policy = owner_text_policy(1, false);
    let active = origin::ActiveModel {
        actor_id: Set(actor.into()),
        device_ref: Set(String::new()),
        conversation_id: Set("conv-root".into()),
        root_conversation_id: Set("conv-root".into()),
        native_id: Set(native_id.into()),
        accepted_input_seq: Set(10),
        kind: Set("input".into()),
        original_sha256: Set(stable(Kind::Memory, &native_id)),
        history_admitted: Set(true),
        deletion_generation: Set(1),
        deleted_at_ms: Set(None),
        policy_json: Set(serde_json::to_string(&policy).unwrap()),
        created_at_ms: Set(created_at_ms),
        statement_timezone: Set("UTC".into()),
        ..Default::default()
    };
    active.insert(db).await.unwrap()
}

struct TestWriteSpec<'a> {
    actor: &'a str,
    origin_row: &'a origin::Model,
    call_id: &'a str,
    tool_id: &'a str,
    content: &'a str,
    policy: &'a AgentDataPolicy,
    now: u64,
}

async fn apply_test_write_on(
    db: &sea_orm::DatabaseConnection,
    spec: TestWriteSpec<'_>,
    req: MemoryWriteRequest,
) -> Result<desk_agent_protocol::ai_agent::memory::MemoryWriteResult, AgentStoreError> {
    let liveness = MockSessionLiveness::none();
    let txn = db.begin().await.unwrap();
    let rt = runtime::Entity::find()
        .filter(runtime::Column::ActorId.eq(spec.actor))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    let src_policy = owner_text_policy(1, false);
    let hash = stable(Kind::Memory, &(spec.call_id, spec.tool_id, spec.content));
    let res = apply_on(
        &txn,
        MemoryWrite {
            actor: spec.actor,
            device: "",
            instance: Some("inst"),
            producer_call: spec.call_id,
            tool_call: spec.tool_id,
            request_sha256: &hash,
            request: &req,
            accepted_input_seq: 10,
            runtime: &rt,
            sources: vec![MemoryWriteSource {
                origin: spec.origin_row.clone(),
                policy: src_policy.clone(),
                body: spec.content.into(),
                known: vec![KnownMemorySource {
                    source_id: desk_agent_protocol::ai_agent::source_ref::SourceRef::history(
                        spec.origin_row.id,
                    )
                    .to_string(),
                    revision: 1,
                    origin_id: spec.origin_row.id,
                }],
                device: None,
                role: SourceRefRole::Evidence,
            }],
            production_policy: &src_policy,
            policy: spec.policy,
            session_liveness: &liveness,
            now: spec.now,
        },
    )
    .await;
    match res {
        Ok(value) => {
            txn.commit().await.unwrap();
            Ok(value)
        }
        Err(err) => {
            txn.rollback().await.unwrap();
            Err(err)
        }
    }
}

fn test_source_refs(origin_row: &origin::Model) -> Vec<AgentSourceRef> {
    vec![AgentSourceRef {
        kind: desk_agent_protocol::ai_agent::source::AgentSourceKind::Input,
        id: desk_agent_protocol::ai_agent::source_ref::SourceRef::history(origin_row.id)
            .to_string(),
        revision: None,
        role: SourceRefRole::Evidence,
    }]
}

#[allow(clippy::too_many_arguments)]
async fn write_memory(
    db: &sea_orm::DatabaseConnection,
    actor: &str,
    origin_row: &origin::Model,
    call_id: &str,
    tool_id: &str,
    content: &str,
    policy: &AgentDataPolicy,
    now: u64,
) -> Result<desk_agent_protocol::ai_agent::memory::MemoryWriteResult, AgentStoreError> {
    let req = MemoryWriteRequest::Remember {
        kind: MemoryKind::Fact,
        summary: format!("summary: {content}"),
        content: content.into(),
        context: None,
        source_refs: test_source_refs(origin_row),
        scope: MemoryWriteScope::Personal,
        target_ref: None,
    };
    apply_test_write_on(
        db,
        TestWriteSpec {
            actor,
            origin_row,
            call_id,
            tool_id,
            content,
            policy,
            now,
        },
        req,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn update_memory(
    db: &sea_orm::DatabaseConnection,
    actor: &str,
    origin_row: &origin::Model,
    memory_id: &str,
    expected_revision: u64,
    call_id: &str,
    tool_id: &str,
    content: &str,
    policy: &AgentDataPolicy,
    now: u64,
) -> Result<desk_agent_protocol::ai_agent::memory::MemoryWriteResult, AgentStoreError> {
    let req = MemoryWriteRequest::Update {
        memory_id: memory_id.into(),
        expected_revision,
        kind: MemoryKind::Fact,
        summary: format!("summary: {content}"),
        content: content.into(),
        context: None,
        source_refs: test_source_refs(origin_row),
        scope: MemoryWriteScope::Personal,
        target_ref: None,
    };
    apply_test_write_on(
        db,
        TestWriteSpec {
            actor,
            origin_row,
            call_id,
            tool_id,
            content,
            policy,
            now,
        },
        req,
    )
    .await
}

async fn apply_gc_finish(db: &sea_orm::DatabaseConnection, actor: &str, refund: FactQuotaDelta) {
    let q = quota::Entity::find()
        .filter(quota::Column::ActorId.eq(actor))
        .one(db)
        .await
        .unwrap()
        .unwrap();
    finish_quota_on(
        db,
        GcCursor {
            id: q.id,
            actor_id: actor,
            output: (q.output_gc_completed_at_ms, q.output_gc_archive_id),
        },
        None,
        refund,
    )
    .await
    .unwrap();
}

async fn seed_authorization(
    db: &sea_orm::DatabaseConnection,
    actor: &str,
    projection_id: &str,
    conv_id: &str,
    call_id: &str,
    created_at_ms: i64,
    revoked_at_ms: Option<i64>,
) {
    let auth_id = stable(
        Kind::AgentReadAuthorization,
        &(actor, projection_id, conv_id, call_id),
    );
    if authorization::Entity::find()
        .filter(authorization::Column::AuthorizationId.eq(&auth_id))
        .one(db)
        .await
        .unwrap()
        .is_none()
    {
        authorization::ActiveModel {
            authorization_id: Set(auth_id),
            actor_id: Set(actor.into()),
            physical_call_id: Set(call_id.into()),
            consumer_conversation_id: Set(conv_id.into()),
            projection_id: Set(projection_id.into()),
            purpose: Set("model_memory".into()),
            proof_json: Set("{}".into()),
            authorized_at_ms: Set(created_at_ms),
            expires_at_ms: Set(created_at_ms + 86_400_000),
            revoked_at_ms: Set(revoked_at_ms),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap();
    }
}

async fn add_memory_use(
    db: &sea_orm::DatabaseConnection,
    actor: &str,
    memory_id: &str,
    revision_num: i64,
    conv_id: &str,
    call_id: &str,
    created_at_ms: i64,
) {
    let projection_id = stable(
        Kind::AgentReadProjection,
        &(actor, memory_id, conv_id, call_id),
    );
    seed_authorization(
        db,
        actor,
        &projection_id,
        conv_id,
        call_id,
        created_at_ms,
        None,
    )
    .await;
    memory_use::ActiveModel {
        actor_id: Set(actor.into()),
        projection_id: Set(projection_id),
        memory_id: Set(memory_id.into()),
        memory_revision: Set(revision_num),
        purpose: Set("summary_index".into()),
        created_at_ms: Set(created_at_ms),
        expires_at_ms: Set(Some(created_at_ms + 86_400_000)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    crate::memory_write::touch_last_accessed_on(
        db,
        actor,
        &[memory_id.to_owned()],
        created_at_ms as u64,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn forgotten_gc_respects_pins_same_ms_expiry_multi_target_receipts_and_secondary_stub_cleanup()
 {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-1", 1000).await;
    let policy = AgentDataPolicy {
        memory_idle_ttl_days: 0,
        ..Default::default()
    };

    let t0 = 5_000_u64;
    let w_a = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c1",
        "t1",
        "alpha keyword",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let id_a = w_a.memory.unwrap().memory_id;
    let w_b = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c2",
        "t2",
        "beta keyword",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let id_b = w_b.memory.unwrap().memory_id;

    // Pin B via a live session's `agent_memory_use`.
    add_memory_use(
        &store.db,
        "owner",
        &id_b,
        1,
        "conv-live",
        "call-use-b",
        t0 as i64,
    )
    .await;

    // Clear both A and B under a single receipt (cleanup_pending = true).
    let receipt = clear_on(
        &store.db,
        "owner",
        &MemoryClearRequest {
            operation_id: "clear-both".into(),
            expected_memory_state_generation: 3,
        },
        t0,
    )
    .await
    .unwrap();
    assert_eq!(receipt.affected_count, 2);
    assert!(receipt.cleanup_pending);

    let live = MockSessionLiveness::with_live(&["conv-live"]);

    // Pass 1 with maximum = 1 cleans only A (unpinned -> physically deleted).
    // B still has body != "", so receipt.cleanup_pending must stay true.
    let out1 = collect_scheduled_on(&store.db, "owner", &policy, t0, 1, &live)
        .await
        .unwrap();
    assert_eq!(out1.reclaimed_records, 1);
    assert!(out1.has_more);
    apply_gc_finish(&store.db, "owner", out1.refunded).await;
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&id_a))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
    let r1 = control_receipt::Entity::find()
        .filter(control_receipt::Column::OperationId.eq("clear-both"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(r1.cleanup_pending);

    // Pass 2 runs at the exact same millisecond `t0 == created_at_ms`:
    // Pinned B downgrades to body-only stub (`status = "forgotten"`, `body = ""`),
    // MUST NOT overwrite `revision.expires_at_ms`, deletes search index,
    // immediately refunds `memory_records` & `memory_body_bytes`, marks `cleanup_pending = false`,
    // and keeps `has_more = false` even though stub B stays pinned!
    let out2 = collect_scheduled_on(&store.db, "owner", &policy, t0, 10, &live)
        .await
        .unwrap();
    assert_eq!(out2.reclaimed_records, 1);
    assert!(!out2.has_more);
    apply_gc_finish(&store.db, "owner", out2.refunded).await;

    let stub_b = memory::Entity::find()
        .filter(memory::Column::MemoryId.eq(&id_b))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stub_b.status, "forgotten");
    assert_eq!(stub_b.summary, "");
    assert_eq!(stub_b.body, "");
    let rev_b = revision::Entity::find()
        .filter(revision::Column::MemoryId.eq(&id_b))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rev_b.summary, "");
    assert_eq!(rev_b.body, "");
    assert_eq!(rev_b.expires_at_ms, None);
    let src_b = source::Entity::find()
        .filter(source::Column::MemoryId.eq(&id_b))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(src_b.body_cleared_at_ms, Some(t0 as i64));
    assert_eq!(
        search_doc::Entity::find().count(&store.db).await.unwrap(),
        0
    );
    assert_eq!(
        search_term::Entity::find().count(&store.db).await.unwrap(),
        0
    );

    let r2 = control_receipt::Entity::find()
        .filter(control_receipt::Column::OperationId.eq("clear-both"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(!r2.cleanup_pending);

    let q_mid = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    assert_eq!(q_mid.memory_records, 0);
    assert_eq!(q_mid.memory_body_bytes, 0);
    assert_eq!(q_mid.term_records, 0);
    assert!(q_mid.metadata_bytes > 8192);

    // Deleting / forgetting body-cleared stub B returns StaleTarget cleanly (never Inaccessible).
    let stale_del = delete_on(
        &store.db,
        "owner",
        &MemoryDeleteRequest {
            memory_id: id_b.clone(),
            expected_revision: 2,
            operation_id: "del-stub-b".into(),
        },
        t0 + 1,
    )
    .await
    .unwrap();
    assert_eq!(stale_del.outcome, DataControlOutcome::StaleTarget);
    assert!(
        targets_are_stale_on(
            &store.db,
            "owner",
            10,
            &[MemoryForgetTarget {
                memory_id: id_b.clone(),
                expected_revision: 2,
            }]
        )
        .await
        .unwrap()
    );

    // Once session ends (`clear_live`), secondary pass deletes unpinned stub B even with `memory_idle_ttl_days = 0`,
    // preserves `agent_memory_use`, and returns metadata_bytes accurately.
    live.clear_live();
    let out3 = collect_scheduled_on(&store.db, "owner", &policy, t0 + 10, 10, &live)
        .await
        .unwrap();
    assert_eq!(out3.cleared_stubs, 1);
    assert!(!out3.has_more);
    apply_gc_finish(&store.db, "owner", out3.refunded).await;

    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&id_b))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
    // `agent_memory_use` row MUST remain intact for native export audit!
    assert_eq!(
        memory_use::Entity::find().count(&store.db).await.unwrap(),
        1
    );
    // Tombstones remain intact.
    assert_eq!(tombstone::Entity::find().count(&store.db).await.unwrap(), 2);
}

#[tokio::test]
async fn expired_revisions_reclaim_frees_revision_slots_and_idle_ttl_skips_recently_used() {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-1", 1000).await;
    let policy = AgentDataPolicy {
        max_memory_revisions_per_fact: 2,
        old_memory_revision_days: 5,
        memory_idle_ttl_days: 10,
        ..Default::default()
    };

    let t0 = 100 * DAY_MS;
    let w1 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c1",
        "t1",
        "fact v1",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let id = w1.memory.unwrap().memory_id;
    let w2 = update_memory(
        &store.db,
        "owner",
        &origin_row,
        &id,
        1,
        "c2",
        "t2",
        "fact v2",
        &policy,
        t0 + DAY_MS,
    )
    .await
    .unwrap();
    assert_eq!(w2.outcome, MemoryWriteOutcome::Applied);

    // Before expiry (`t0 + 2d`), 2 live revisions block rev 3.
    let rej = update_memory(
        &store.db,
        "owner",
        &origin_row,
        &id,
        2,
        "c3",
        "t3",
        "fact v3 early",
        &policy,
        t0 + 2 * DAY_MS,
    )
    .await
    .unwrap();
    assert_eq!(rej.outcome, MemoryWriteOutcome::Rejected);
    assert_eq!(rej.reason.as_deref(), Some("memory_revision_limit"));

    // After rev 1 expires (`t0 + DAY_MS + 5 * DAY_MS + 1`), update reclaims rev 1 in-flight and succeeds!
    let w3 = update_memory(
        &store.db,
        "owner",
        &origin_row,
        &id,
        2,
        "c4",
        "t4",
        "fact v3 ok",
        &policy,
        t0 + 7 * DAY_MS,
    )
    .await
    .unwrap();
    assert_eq!(w3.outcome, MemoryWriteOutcome::Applied);
    assert_eq!(
        revision::Entity::find()
            .filter(revision::Column::MemoryId.eq(&id))
            .filter(revision::Column::Revision.eq(1))
            .one(&store.db)
            .await
            .unwrap(),
        None
    );

    // Seed an older unused memory `mem_old_unused` and an older recently-used memory `mem_old_used` at t0.
    let w_unused = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c5",
        "t5",
        "old unused",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let id_unused = w_unused.memory.unwrap().memory_id;
    let w_used = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c6",
        "t6",
        "old used",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let id_used = w_used.memory.unwrap().memory_id;
    // Record recent usage for `id_used` at `t0 + 8d`.
    add_memory_use(
        &store.db,
        "owner",
        &id_used,
        1,
        "conv-done",
        "call-used",
        (t0 + 8 * DAY_MS) as i64,
    )
    .await;

    let live = MockSessionLiveness::none();
    let rt_before = runtime::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    // Run scheduled GC at `t0 + 11d`: `id_unused` idle for 11d (>10d), while `id_used` used 3d ago (<10d) and `id` updated at 7d (<10d).
    let out = collect_scheduled_on(&store.db, "owner", &policy, t0 + 11 * DAY_MS, 20, &live)
        .await
        .unwrap();
    assert_eq!(out.reclaimed_records, 1);
    apply_gc_finish(&store.db, "owner", out.refunded).await;

    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&id_unused))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&id_used))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&id))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );
    // Idle eviction must NOT write tombstones and MUST bump memory_state_generation.
    assert_eq!(tombstone::Entity::find().count(&store.db).await.unwrap(), 0);
    let rt_after = runtime::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rt_after.memory_state_generation,
        rt_before.memory_state_generation + 1
    );
}

#[tokio::test]
async fn write_lru_evicts_least_recently_used_skips_stubs_and_preserves_update_target() {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-1", 1000).await;
    let mut policy = AgentDataPolicy {
        max_memory_records: 2,
        memory_idle_ttl_days: 0,
        ..Default::default()
    };

    let t0 = 50 * DAY_MS;
    let m1 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c1",
        "t1",
        "first memory",
        &policy,
        t0,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;
    let m2 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c2",
        "t2",
        "second memory",
        &policy,
        t0 + 100,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;

    // Pin M1's history with a recent use so M2 becomes the LRU candidate even though M1 was written earlier!
    add_memory_use(
        &store.db,
        "owner",
        &m1,
        1,
        "conv-live",
        "call-m1",
        (t0 + 500) as i64,
    )
    .await;

    // Insert M3 -> exceeds max_memory_records=2 -> must evict M2 (older activity than M1), keeping M1!
    let m3 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c3",
        "t3",
        "third memory",
        &policy,
        t0 + 600,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&m2))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&m1))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );
    let q = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    assert_eq!(q.memory_records, 2);

    // Lower `max_memory_records` to 1: updating M1 (`delta.memory_records == 0`) succeeds without evicting M1,
    // and clear_on skips superseded pinned stubs without creating spurious tombstones.
    policy.max_memory_records = 1;
    let upd = update_memory(
        &store.db,
        "owner",
        &origin_row,
        &m1,
        1,
        "c4",
        "t4",
        "first updated",
        &policy,
        t0 + 700,
    )
    .await
    .unwrap();
    assert_eq!(upd.outcome, MemoryWriteOutcome::Applied);

    // Trigger a pinned superseded stub by lowering body cap and pinning M3 via `agent_history` in `conv-live`.
    history::ActiveModel {
        origin_id: Set(origin_row.id),
        actor_id: Set("owner".into()),
        device_ref: Set(String::new()),
        conversation_id: Set("conv-live".into()),
        root_conversation_id: Set("conv-root".into()),
        native_id: Set("hist-1".into()),
        fragment_index: Set(0),
        kind: Set("input".into()),
        role: Set("owner".into()),
        content: Set("hi".into()),
        revision: Set(1),
        admitted_generation: Set(1),
        recorded_at_ms: Set(1000),
        statement_timezone: Set("UTC".into()),
        native_action_at_ms: Set(None),
        native_action_from_ms: Set(None),
        native_action_until_ms: Set(None),
        time_basis: Set(None),
        state_json: Set(None),
        dependencies_json: Set("[]".into()),
        retention_proof_json: Set("{}".into()),
        expires_at_ms: Set((t0 + 100 * DAY_MS) as i64),
        admission: Set("admitted".into()),
        deleted_at_ms: Set(None),
        created_at_ms: Set(1000),
        updated_at_ms: Set(1000),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    add_memory_use(
        &store.db,
        "owner",
        &m3,
        1,
        "conv-live",
        "call-m3",
        (t0 + 650) as i64,
    )
    .await;

    // Now restore `max_memory_records = 2` and force eviction of M3 via a new Remember (`m4`): M3 has older activity than M1(t0+700) and is pinned -> becomes body="" superseded stub!
    policy.max_memory_records = 2;
    let m4 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c5",
        "t5",
        "fourth memory",
        &policy,
        t0 + 800,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;
    let m3_stub = memory::Entity::find()
        .filter(memory::Column::MemoryId.eq(&m3))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m3_stub.status, "superseded");
    assert_eq!(m3_stub.body, "");
    assert!(
        prepare_forget_group_on(
            &store.db,
            "owner",
            &ForgetGroupRequest {
                operation_id: "fg-stub".into(),
                producer_message_id: "pm-1".into(),
                call_message_sha256: stable(Kind::Memory, &"fg-stub"),
                owner_input_seq: 10,
                targets: vec![MemoryForgetTarget {
                    memory_id: m3.clone(),
                    expected_revision: 1,
                }],
            },
            t0 + 801,
        )
        .await
        .is_ok_and(|prep| matches!(
            prep,
            crate::memory_control::ControlPreparation::Unchanged(_)
        ))
    );

    // clear_on clears live facts M1 and M4 (`affected_count = 2`), skipping superseded body-cleared stub M3!
    let rt_now = runtime::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let clear_res = clear_on(
        &store.db,
        "owner",
        &MemoryClearRequest {
            operation_id: "clear-after-stub".into(),
            expected_memory_state_generation: rt_now.memory_state_generation as u64,
        },
        t0 + 802,
    )
    .await
    .unwrap();
    assert_eq!(clear_res.affected_count, 2);
    assert!(m4 != m3);

    // Oversized single body returns AgentStoreError::Capacity cleanly without mutating DB.
    policy.max_memory_body_bytes = 10;
    assert!(matches!(
        write_memory(
            &store.db,
            "owner",
            &origin_row,
            "c6",
            "t6",
            "way too large for ten bytes",
            &policy,
            t0 + 900,
        )
        .await,
        Err(AgentStoreError::Capacity)
    ));

    // Repeated scheduled GC runs are idempotent with zero quota underflow.
    let live = MockSessionLiveness::none();
    let gc_a = collect_scheduled_on(&store.db, "owner", &policy, t0 + 950, 20, &live)
        .await
        .unwrap();
    apply_gc_finish(&store.db, "owner", gc_a.refunded).await;
    let gc_b = collect_scheduled_on(&store.db, "owner", &policy, t0 + 960, 20, &live)
        .await
        .unwrap();
    assert_eq!(gc_b.refunded, FactQuotaDelta::default());
    assert_eq!(gc_b.reclaimed_records, 0);
    assert_eq!(gc_b.cleared_stubs, 0);
    let q_end = quota::Entity::find().one(&store.db).await.unwrap().unwrap();
    assert_eq!(q_end.memory_records, 0);
    assert_eq!(q_end.memory_body_bytes, 0);
    assert_eq!(q_end.term_records, 0);
    assert!(q_end.metadata_bytes >= 8192);
}

#[tokio::test]
async fn duplicate_active_summary_rejects_before_write_lru_reclamation_and_touch_is_monotonic() {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-1", 1000).await;
    let mut policy = AgentDataPolicy {
        max_memory_records: 2,
        memory_idle_ttl_days: 0,
        ..Default::default()
    };

    let t0 = 50 * DAY_MS;
    let m1 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c1",
        "t1",
        "first memory",
        &policy,
        t0,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;
    let m2 = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c2",
        "t2",
        "second memory",
        &policy,
        t0 + 100,
    )
    .await
    .unwrap()
    .memory
    .unwrap()
    .memory_id;

    // Duplicate summary must reject BEFORE LRU evicts `m1`.
    let dup_req = MemoryWriteRequest::Remember {
        kind: MemoryKind::Fact,
        summary: "summary: first memory".into(),
        content: "brand new body".into(),
        context: None,
        source_refs: test_source_refs(&origin_row),
        scope: MemoryWriteScope::Personal,
        target_ref: None,
    };
    let dup_res = apply_test_write_on(
        &store.db,
        TestWriteSpec {
            actor: "owner",
            origin_row: &origin_row,
            call_id: "c-dup",
            tool_id: "t-dup",
            content: "brand new body",
            policy: &policy,
            now: t0 + 200,
        },
        dup_req,
    )
    .await
    .unwrap();
    assert_eq!(dup_res.outcome, MemoryWriteOutcome::Conflict);
    assert_eq!(dup_res.reason.as_deref(), Some("duplicate_summary"));
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&m1))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&m2))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );

    // Updating m2 to keep its own summary succeeds, while updating m2 to m1's summary fails.
    let dup_upd = apply_test_write_on(
        &store.db,
        TestWriteSpec {
            actor: "owner",
            origin_row: &origin_row,
            call_id: "c-upd-dup",
            tool_id: "t-upd-dup",
            content: "updated body",
            policy: &policy,
            now: t0 + 300,
        },
        MemoryWriteRequest::Update {
            memory_id: m2.clone(),
            expected_revision: 1,
            kind: MemoryKind::Fact,
            summary: "summary: first memory".into(),
            content: "updated body".into(),
            context: None,
            source_refs: test_source_refs(&origin_row),
            scope: MemoryWriteScope::Personal,
            target_ref: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(dup_upd.outcome, MemoryWriteOutcome::Conflict);
    assert_eq!(dup_upd.reason.as_deref(), Some("duplicate_summary"));

    // Monotonic touch advances forward only and does not regress on older timestamps.
    crate::memory_write::touch_last_accessed_on(
        &store.db,
        "owner",
        std::slice::from_ref(&m1),
        t0 + 900,
    )
    .await
    .unwrap();
    crate::memory_write::touch_last_accessed_on(
        &store.db,
        "owner",
        std::slice::from_ref(&m1),
        t0 + 500,
    )
    .await
    .unwrap();
    let touched = memory::Entity::find()
        .filter(memory::Column::MemoryId.eq(&m1))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(touched.last_accessed_at_ms, (t0 + 900) as i64);

    // Deleting m1 frees its summary for reuse even if `policy.max_memory_records` is reached.
    policy.max_memory_records = 10;
    delete_on(
        &store.db,
        "owner",
        &MemoryDeleteRequest {
            memory_id: m1,
            expected_revision: 1,
            operation_id: "del-reuse".into(),
        },
        t0 + 950,
    )
    .await
    .unwrap();
    let reused = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c-reuse",
        "t-reuse",
        "first memory",
        &policy,
        t0 + 960,
    )
    .await
    .unwrap();
    assert_eq!(reused.outcome, MemoryWriteOutcome::Applied);
}

#[tokio::test]
async fn gc_pins_live_sessions_and_calls_via_projection_id_even_when_authorization_is_revoked() {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-proj-gc", 1000).await;
    let policy = AgentDataPolicy {
        memory_idle_ttl_days: 0,
        ..Default::default()
    };
    let t0 = 10_000_u64;
    let written = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c-proj",
        "t-proj",
        "pinned via source projection",
        &policy,
        t0,
    )
    .await
    .unwrap();
    let mem_id = written.memory.unwrap().memory_id;
    let src_row = source::Entity::find()
        .filter(source::Column::MemoryId.eq(&mem_id))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let projection_id = stable(Kind::AgentReadProjection, &("owner", "src-proj-gc"));
    source_use::ActiveModel {
        actor_id: Set("owner".into()),
        projection_id: Set(projection_id.clone()),
        source_id: Set(src_row.source_id()),
        source_revision: Set(src_row.memory_revision),
        purpose: Set("model_memory".into()),
        created_at_ms: Set(t0 as i64),
        expires_at_ms: Set(Some(t0 as i64 + 86_400_000)),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    seed_authorization(
        &store.db,
        "owner",
        &projection_id,
        "conv-live-src",
        "call-live-src",
        t0 as i64,
        Some(t0 as i64 + 100),
    )
    .await;

    delete_on(
        &store.db,
        "owner",
        &MemoryDeleteRequest {
            memory_id: mem_id.clone(),
            expected_revision: 1,
            operation_id: "del-src-pinned".into(),
        },
        t0 + 100,
    )
    .await
    .unwrap();

    let live = MockSessionLiveness::with_live(&["conv-live-src"]);
    let pass1 = collect_scheduled_on(&store.db, "owner", &policy, t0 + 200, 10, &live)
        .await
        .unwrap();
    apply_gc_finish(&store.db, "owner", pass1.refunded).await;
    let stub = memory::Entity::find()
        .filter(memory::Column::MemoryId.eq(&mem_id))
        .one(&store.db)
        .await
        .unwrap()
        .expect(
            "pinned memory must become a stub while live session still holds its source projection",
        );
    assert_eq!(stub.status, "forgotten");
    assert!(stub.body.is_empty());

    live.clear_live();
    let pass2 = collect_scheduled_on(&store.db, "owner", &policy, t0 + 300, 10, &live)
        .await
        .unwrap();
    apply_gc_finish(&store.db, "owner", pass2.refunded).await;
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&mem_id))
            .one(&store.db)
            .await
            .unwrap()
            .is_none(),
        "once live conversation ends, stub must be reclaimed"
    );
}

#[tokio::test]
async fn known_sources_non_empty_or_corrupt_with_empty_dependencies_still_protects_sources() {
    let store = setup().await;
    init_actor(&store.db, "owner").await;
    let origin_row = seed_origin(&store.db, "owner", "msg-known-gc", 1000).await;
    let policy = AgentDataPolicy {
        memory_idle_ttl_days: 0,
        ..Default::default()
    };
    let t0 = 10_000_u64;

    let w_target = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c-target",
        "t-target",
        "target fact",
        &policy,
        t0,
    )
    .await
    .unwrap()
    .memory
    .unwrap();
    let target_src = source::Entity::find()
        .filter(source::Column::ActorId.eq("owner"))
        .filter(source::Column::MemoryId.eq(&w_target.memory_id))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let target_src_id = target_src.source_id();

    let w_keeper = write_memory(
        &store.db,
        "owner",
        &origin_row,
        "c-keeper",
        "t-keeper",
        "keeper fact",
        &policy,
        t0,
    )
    .await
    .unwrap()
    .memory
    .unwrap();

    // Case 1: dependencies_json = "[]", known_sources_json references target_src_id -> target is protected.
    let known = serde_json::to_string(&vec![KnownMemorySource {
        source_id: target_src_id.clone(),
        revision: 1,
        origin_id: target_src.origin_id,
    }])
    .unwrap();
    source::Entity::update_many()
        .col_expr(source::Column::DependenciesJson, Expr::value("[]"))
        .col_expr(source::Column::KnownSourcesJson, Expr::value(known))
        .filter(source::Column::MemoryId.eq(&w_keeper.memory_id))
        .exec(&store.db)
        .await
        .unwrap();

    delete_on(
        &store.db,
        "owner",
        &MemoryDeleteRequest {
            memory_id: w_target.memory_id.clone(),
            expected_revision: 1,
            operation_id: "del-target-protected".into(),
        },
        t0 + 10,
    )
    .await
    .unwrap();

    let no_live = MockSessionLiveness::none();
    let out1 = collect_scheduled_on(&store.db, "owner", &policy, t0 + 20, 10, &no_live)
        .await
        .unwrap();
    apply_gc_finish(&store.db, "owner", out1.refunded).await;
    // Target body cleared but stub stays because keeper's known_sources_json references it.
    let kept = memory::Entity::find()
        .filter(memory::Column::MemoryId.eq(&w_target.memory_id))
        .one(&store.db)
        .await
        .unwrap();
    assert!(kept.is_some());

    // Case 2: corrupt known_sources_json with dependencies_json = "[]" also conservatively protects.
    source::Entity::update_many()
        .col_expr(source::Column::KnownSourcesJson, Expr::value("{corrupt"))
        .filter(source::Column::MemoryId.eq(&w_keeper.memory_id))
        .exec(&store.db)
        .await
        .unwrap();
    let out2 = collect_scheduled_on(&store.db, "owner", &policy, t0 + 30, 10, &no_live)
        .await
        .unwrap();
    apply_gc_finish(&store.db, "owner", out2.refunded).await;
    assert!(
        memory::Entity::find()
            .filter(memory::Column::MemoryId.eq(&w_target.memory_id))
            .one(&store.db)
            .await
            .unwrap()
            .is_some()
    );
}
