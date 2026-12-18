use super::*;
mod group;
use crate::entity::{
    agent_device_binding as binding, agent_memory as fact, agent_memory_revision as fact_revision,
    agent_memory_source as evidence, agent_memory_tombstone as tombstone, agent_origin as origin,
};
use desk_agent_protocol::ai_agent::{
    memory::{DataControlOutcome, MemoryClearRequest, MemoryDeleteRequest, MemoryListRequest},
    source::HistoryDependency,
};
use desk_diagnose_core::{
    ai_agent::memory_control::KnownMemorySource,
    native_ids::{self, Kind},
};
use sea_orm::PaginatorTrait;

pub(super) async fn seed(store: &TestStore, actor: i32, label: &str) -> (String, String, i64) {
    let body = format!("Prefer Chinese for {label}");
    seed_with_body(store, actor, label, &body).await
}

pub(super) async fn seed_with_body(
    store: &TestStore,
    actor: i32,
    label: &str,
    body: &str,
) -> (String, String, i64) {
    store
        .settings(actor, &AgentDataPolicy::default())
        .await
        .unwrap();
    let actor = actor.to_string();
    ensure_quota_on(&store.db, &actor).await.unwrap();
    let previous = runtime_on(&store.db, &actor).await.unwrap();
    let accepted_seq = increment(previous.input_seq).unwrap().max(2);
    let generation = increment(previous.memory_state_generation).unwrap();
    let config = store.db.config_read().await;
    let audience = format!("offline-device-{label}");
    let device_ref = native_ids::stable(
        Kind::AgentDeviceBinding,
        &(&config.metadata.instance, &audience),
    );
    binding::ActiveModel {
        binding_id: Set(device_ref.clone()),
        instance_id: Set(config.metadata.instance.clone()),
        audience: Set(audience),
        device_name: Set(Some(label.into())),
        first_seen_at_ms: Set(1),
        last_seen_at_ms: Set(1),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    let policy = desk_diagnose_core::ai_agent::source::owner_text_policy(1, false);
    let origin_id = origin::ActiveModel {
        actor_id: Set(actor.clone()),
        device_ref: Set(device_ref.clone()),
        conversation_id: Set(format!("conversation-{label}")),
        root_conversation_id: Set(format!("conversation-{label}")),
        native_id: Set(native_ids::stable(Kind::Message, &label)),
        accepted_input_seq: Set(accepted_seq),
        kind: Set("input".into()),
        original_sha256: Set(format!("{:x}", Sha256::digest(b"I prefer Chinese"))),
        deletion_generation: Set(1),
        deleted_at_ms: Set(None),
        policy_json: Set(serde_json::to_string(&policy).unwrap()),
        created_at_ms: Set(1),
        statement_timezone: Set("UTC".into()),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap()
    .id;
    let memory_id = native_ids::stable(Kind::Memory, &(actor.as_str(), label));
    let source_id = native_ids::fixture_memory_source_id(&(label, "evidence"));
    let known = KnownMemorySource {
        source_id: native_ids::fixture_source_id(&(label, "original")),
        revision: 1,
        origin_id,
    };
    let body = body.to_owned();
    let fact_row = fact::ActiveModel {
        memory_id: Set(memory_id.clone()),
        actor_id: Set(actor.clone()),
        scope_key: Set("personal".into()),
        device_ref: Set(String::new()),
        summary: Set(format!("Summary: {label}")),
        body: Set(body.clone()),
        context: Set(Some("Owner preference".into())),
        revision: Set(1),
        state_generation: Set(generation),
        status: Set("active".into()),
        accepted_input_seq: Set(accepted_seq),
        observed_at_ms: Set(1),
        updated_at_ms: Set(1),
        last_accessed_at_ms: Set(1),
        valid_from_ms: Set(1),
        valid_until_ms: Set(None),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    let evidence_row = evidence::ActiveModel {
        id: Set(desk_agent_data_store::source_rows::memory(&source_id)),
        memory_id: Set(memory_id.clone()),
        memory_revision: Set(1),
        actor_id: Set(actor.clone()),
        origin_id: Set(origin_id),
        role: Set("evidence".into()),
        body: Set("I prefer Chinese".into()),
        retained_bytes: Set("I prefer Chinese".len() as i32),
        body_cleared_at_ms: Set(None),
        dependencies_json: Set("[]".into()),
        known_sources_json: Set(serde_json::to_string(&vec![known.clone()]).unwrap()),
        forget_sources_json: Set(serde_json::to_string(&vec![known]).unwrap()),
        retention_proof_json: Set("{}".into()),
        policy_json: Set(serde_json::to_string(&policy).unwrap()),
        source_device_json: Set(None),
        observed_at_ms: Set(1),
        statement_timezone: Set("UTC".into()),
        revoked_at_ms: Set(None),
        expires_at_ms: Set(None),
    }
    .insert(&store.db)
    .await
    .unwrap();
    let rev_row = fact_revision::ActiveModel {
        memory_id: Set(memory_id.clone()),
        revision: Set(1),
        state_generation: Set(generation),
        actor_id: Set(actor.clone()),
        producer_call_id: Set(format!("call-{label}")),
        tool_call_id: Set(format!("tool-{label}")),
        logical_mutation_id: Set(format!("fixture-{label}")),
        write_outcome: Set("applied".into()),
        summary: Set(format!("Summary: {label}")),
        body: Set(body.clone()),
        context: Set(Some("Owner preference".into())),
        status: Set("active".into()),
        accepted_input_seq: Set(accepted_seq),
        dependencies_json: Set("[]".into()),
        created_at_ms: Set(1),
        expires_at_ms: Set(None),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    let quota_delta = desk_agent_data_store::memory_quota::FactQuotaDelta {
        memory_records: 1,
        memory_body_bytes: desk_agent_data_store::memory_quota::memory_body(&fact_row).unwrap()
            + desk_agent_data_store::memory_quota::version_body(&rev_row).unwrap()
            + i64::from(evidence_row.retained_bytes),
        term_records: 0,
        metadata_bytes: desk_agent_data_store::memory_quota::memory_metadata(&fact_row).unwrap()
            + desk_agent_data_store::memory_quota::version_metadata(&rev_row).unwrap()
            + desk_agent_data_store::memory_quota::source_metadata(&evidence_row).unwrap(),
    };
    desk_agent_data_store::memory_quota::apply_on(
        &store.db,
        &actor,
        quota_delta,
        &AgentDataPolicy::default(),
    )
    .await
    .unwrap();
    runtime::Entity::update_many()
        .col_expr(
            runtime::Column::InputSeq,
            sea_orm::sea_query::Expr::value(accepted_seq.max(10)),
        )
        .col_expr(
            runtime::Column::MemoryStateGeneration,
            sea_orm::sea_query::Expr::value(generation),
        )
        .col_expr(
            runtime::Column::Revision,
            sea_orm::sea_query::Expr::value(increment(previous.revision).unwrap()),
        )
        .filter(runtime::Column::ActorId.eq(actor))
        .exec(&store.db)
        .await
        .unwrap();
    rebuild_evidence_proof(store, &source_id).await;
    (memory_id, source_id, origin_id)
}

pub(super) async fn rebuild_evidence_proof(store: &TestStore, source_id: &str) {
    use desk_agent_protocol::ai_agent::source::{AgentSourceKind, SourceRefRole, SourceUsePolicy};
    use desk_diagnose_core::ai_agent::memory_evidence::{
        MemoryEvidenceRetentionProof, MemoryEvidenceSnapshot,
    };
    let source = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(source_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let original = origin::Entity::find()
        .filter(origin::Column::Id.eq(source.origin_id))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let version = fact_revision::Entity::find()
        .filter(fact_revision::Column::MemoryId.eq(&source.memory_id))
        .filter(fact_revision::Column::Revision.eq(source.memory_revision))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let origin_policy: SourceUsePolicy = serde_json::from_str(&original.policy_json).unwrap();
    let evidence_policy: SourceUsePolicy = serde_json::from_str(&source.policy_json).unwrap();
    let known: Vec<KnownMemorySource> = serde_json::from_str(&source.known_sources_json).unwrap();
    let forget: Vec<KnownMemorySource> = serde_json::from_str(&source.forget_sources_json).unwrap();
    let dependencies: Vec<HistoryDependency> =
        serde_json::from_str(&source.dependencies_json).unwrap();
    let proof = MemoryEvidenceRetentionProof::from_snapshot(&MemoryEvidenceSnapshot {
        retained_origins: &[],
        actor_id: &source.actor_id,
        memory_id: &source.memory_id,
        memory_revision: unsigned(source.memory_revision).unwrap(),
        memory_accepted_input_seq: unsigned(version.accepted_input_seq).unwrap(),
        role: SourceRefRole::Evidence,
        body: &source.body,
        origin_id: original.id,
        origin_kind: AgentSourceKind::Input,
        origin_deletion_generation: unsigned(original.deletion_generation).unwrap(),
        origin_accepted_input_seq: unsigned(original.accepted_input_seq).unwrap(),
        recorded_at_unix_ms: unsigned(source.observed_at_ms).unwrap(),
        statement_timezone: &source.statement_timezone,
        origin_policy: &origin_policy,
        evidence_policy: &evidence_policy,
        known_sources: &known,
        forget_sources: &forget,
        production_dependencies: &dependencies,
    })
    .unwrap();
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::RetentionProofJson,
            sea_orm::sea_query::Expr::value(serde_json::to_string(&proof).unwrap()),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(source_id)))
        .exec(&store.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn owner_management_is_available_when_file_settings_disable_model_memory_and_search() {
    let store = setup().await;
    let (memory_id, _, _) = seed(&store, 1, "A").await;
    let policy = AgentDataPolicy::default();
    let current = store.settings(1, &policy).await.unwrap();
    store
        .update_settings(
            1,
            &AgentDataSettingsUpdate {
                expected_revision: current.revision,
                automatic_memory_enabled: false,
                model_history_search_enabled: false,

                explanation_version: 1,
            },
            &policy,
        )
        .await
        .unwrap();
    let listed = store
        .memories(1, &MemoryListRequest::default(), &policy, 100 * 86_400_000)
        .await
        .unwrap();
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].memory_id, memory_id);
    assert!(
        !crate::agent_data_config::settings(&store.db)
            .await
            .automatic_memory_enabled
    );
    assert!(matches!(
        ensure_runtime_on(&store.db, "2").await,
        Err(AgentStoreError::Inaccessible)
    ));
    let removed = store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id,
                expected_revision: 1,
                operation_id: "delete-while-disabled".into(),
            },
            &policy,
            100 * 86_400_000,
        )
        .await
        .unwrap();
    assert_eq!(removed.outcome, DataControlOutcome::Applied);
}

#[tokio::test]
async fn delete_revokes_evidence_and_replay_preserves_generations_and_original_history_origin() {
    let store = setup().await;
    let (memory_id, source_id, origin_id) = seed(&store, 1, "A").await;
    let policy = AgentDataPolicy::default();
    let request = MemoryDeleteRequest {
        memory_id: memory_id.clone(),
        expected_revision: 1,
        operation_id: "delete-A".into(),
    };
    let applied = store
        .forget_memory(1, &request, &policy, 1000)
        .await
        .unwrap();
    assert_eq!(applied.outcome, DataControlOutcome::Applied);
    assert_eq!(applied.affected_count, 1);
    assert!(applied.cleanup_pending);
    let after = runtime_on(&store.db, "1").await.unwrap();
    assert_eq!(after.input_seq, 11);
    assert_eq!(after.learning_cutoff_input_seq, 0);
    assert!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .is_empty()
    );
    let source = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(source_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.revoked_at_ms, Some(1000));
    let original = origin::Entity::find()
        .filter(origin::Column::Id.eq(origin_id))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(original.deleted_at_ms, None);
    let replayed = store
        .forget_memory(1, &request, &policy, 2000)
        .await
        .unwrap();
    assert_eq!(replayed.outcome, DataControlOutcome::AlreadyApplied);
    assert_eq!(replayed.control_generation, applied.control_generation);
    assert_eq!(runtime_on(&store.db, "1").await.unwrap(), after);
    assert_eq!(tombstone::Entity::find().count(&store.db).await.unwrap(), 1);
    let mut changed = request;
    changed.expected_revision = 2;
    assert!(matches!(
        store.forget_memory(1, &changed, &policy, 3000).await,
        Err(AgentStoreError::Invalid(_))
    ));
    assert_eq!(runtime_on(&store.db, "1").await.unwrap(), after);
}

#[tokio::test]
async fn stale_delete_and_clear_do_not_revoke_newer_facts_and_clear_replay_does_not_repeat() {
    let store = setup().await;
    let (memory_id, _, _) = seed(&store, 1, "A").await;
    let policy = AgentDataPolicy::default();
    let state = runtime_on(&store.db, "1").await.unwrap();
    let stale = store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id,
                expected_revision: 99,
                operation_id: "stale".into(),
            },
            &policy,
            1000,
        )
        .await
        .unwrap();
    assert_eq!(stale.outcome, DataControlOutcome::StaleTarget);
    assert_eq!(runtime_on(&store.db, "1").await.unwrap(), state);
    let stale_clear = store
        .clear_memories(
            1,
            &MemoryClearRequest {
                operation_id: "clear-stale".into(),
                expected_memory_state_generation: 99,
            },
            &policy,
            1000,
        )
        .await
        .unwrap();
    assert_eq!(stale_clear.outcome, DataControlOutcome::StaleTarget);
    assert_eq!(runtime_on(&store.db, "1").await.unwrap(), state);
    let request = MemoryClearRequest {
        operation_id: "clear-A".into(),
        expected_memory_state_generation: unsigned(state.memory_state_generation).unwrap(),
    };
    let cleared = store
        .clear_memories(1, &request, &policy, 2000)
        .await
        .unwrap();
    assert_eq!(cleared.affected_count, 1);
    let after = runtime_on(&store.db, "1").await.unwrap();
    assert_eq!(after.learning_cutoff_input_seq, 11);
    seed(&store, 1, "new-assertion").await;
    let replay = store
        .clear_memories(1, &request, &policy, 3000)
        .await
        .unwrap();
    assert_eq!(replay.outcome, DataControlOutcome::AlreadyApplied);
    let remaining = store
        .memories(1, &MemoryListRequest::default(), &policy, 3000)
        .await
        .unwrap();
    assert_eq!(remaining.memories.len(), 1);
    assert!(remaining.memories[0].content.contains("new-assertion"));
}

#[tokio::test]
async fn device_or_full_producer_dependency_revocation_hides_a_fact_before_cleanup() {
    let store = setup().await;
    let (_, _, other_origin) = seed(&store, 1, "B").await;
    let (memory_id, source_id, origin_id) = seed(&store, 1, "A").await;
    let dependency = HistoryDependency {
        source_id: native_ids::fixture_source_id(&"producer"),
        source_revision: 1,
        origin_id: other_origin,
        origin_deletion_generation: 1,
        policy_revision: 1,
        expires_at_unix_ms: None,
    };
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::DependenciesJson,
            sea_orm::sea_query::Expr::value(serde_json::to_string(&vec![dependency]).unwrap()),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .exec(&store.db)
        .await
        .unwrap();
    rebuild_evidence_proof(&store, &source_id).await;
    let before = store
        .memories(
            1,
            &MemoryListRequest::default(),
            &AgentDataPolicy::default(),
            999,
        )
        .await
        .unwrap();
    assert!(before.memories.iter().any(|row| row.memory_id == memory_id));
    origin::Entity::update_many()
        .col_expr(
            origin::Column::DeletedAtMs,
            sea_orm::sea_query::Expr::value(1000),
        )
        .filter(origin::Column::Id.eq(other_origin))
        .exec(&store.db)
        .await
        .unwrap();
    let list = store
        .memories(
            1,
            &MemoryListRequest::default(),
            &AgentDataPolicy::default(),
            1001,
        )
        .await
        .unwrap();
    assert!(list.memories.iter().all(|row| row.memory_id != memory_id));
    assert!(
        origin::Entity::find()
            .filter(origin::Column::Id.eq(origin_id))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap()
            .deleted_at_ms
            .is_none()
    );
    // The owner can still remove inaccessible data using a previously seen identity.
    assert_eq!(
        store
            .forget_memory(
                1,
                &MemoryDeleteRequest {
                    memory_id,
                    expected_revision: 1,
                    operation_id: "remove-restricted".into()
                },
                &AgentDataPolicy::default(),
                1002
            )
            .await
            .unwrap()
            .outcome,
        DataControlOutcome::Applied
    );
}

#[tokio::test]
async fn pagination_is_owner_scoped_and_rejects_a_changed_generation() {
    let store = setup().await;
    seed(&store, 1, "A").await;
    seed(&store, 1, "B").await;
    let policy = AgentDataPolicy::default();
    let first = store
        .memories(
            1,
            &MemoryListRequest {
                limit: 1,
                ..Default::default()
            },
            &policy,
            100,
        )
        .await
        .unwrap();
    let request = MemoryListRequest {
        limit: 1,
        cursor: first.next_cursor.clone(),
        memory_state_generation: Some(first.memory_state_generation),
        control_generation: Some(first.control_generation),
        ..Default::default()
    };
    let second = store.memories(1, &request, &policy, 100).await.unwrap();
    assert_eq!(second.memories.len(), 1);
    assert_ne!(first.memories[0].memory_id, second.memories[0].memory_id);
    store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id: first.memories[0].memory_id.clone(),
                expected_revision: 1,
                operation_id: "change-list".into(),
            },
            &policy,
            200,
        )
        .await
        .unwrap();
    assert!(matches!(
        store.memories(1, &request, &policy, 300).await,
        Err(AgentStoreError::Stale { .. })
    ));
}

pub(super) async fn seed_original_history(store: &TestStore, source_id: &str) -> String {
    use crate::entity::{agent_history as history, agent_search_document as document};
    use desk_diagnose_core::ai_agent::source::HistoryRetentionProof;
    let evidence = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(source_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let known: Vec<KnownMemorySource> = serde_json::from_str(&evidence.known_sources_json).unwrap();
    let original = origin::Entity::find()
        .filter(origin::Column::Id.eq(evidence.origin_id))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let policy: desk_agent_protocol::ai_agent::source::SourceUsePolicy =
        serde_json::from_str(&original.policy_json).unwrap();
    origin::Entity::update_many()
        .col_expr(
            origin::Column::HistoryAdmitted,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(origin::Column::Id.eq(original.id))
        .exec(&store.db)
        .await
        .unwrap();
    let body = evidence.body;
    let expires = 90 * 86_400_000i64;
    let proof = HistoryRetentionProof {
        actor_id: original.actor_id.clone(),
        device_ref: original.device_ref.clone(),
        accepted_input_seq: unsigned(original.accepted_input_seq).unwrap(),
        original_envelope_id: "owner-input-envelope".into(),
        source_policy: policy,
        recorded_at_unix_ms: 1,
        statement_timezone: "UTC".into(),
        expires_at_unix_ms: expires as u64,
    };
    history::ActiveModel {
        id: Set(desk_agent_data_store::source_rows::history(
            &known[0].source_id,
        )),
        origin_id: Set(original.id),
        actor_id: Set(original.actor_id.clone()),
        device_ref: Set(original.device_ref.clone()),
        conversation_id: Set(original.conversation_id.clone()),
        root_conversation_id: Set(original.root_conversation_id.clone()),
        native_id: Set(original.native_id),
        fragment_index: Set(0),
        kind: Set("input".into()),
        role: Set("user".into()),
        content: Set(body.clone()),
        revision: Set(1),
        admitted_generation: Set(1),
        recorded_at_ms: Set(1),
        statement_timezone: Set("UTC".into()),
        native_action_at_ms: Set(None),
        native_action_from_ms: Set(None),
        native_action_until_ms: Set(None),
        time_basis: Set(None),
        state_json: Set(None),
        dependencies_json: Set("[]".into()),
        retention_proof_json: Set(serde_json::to_string(&proof).unwrap()),
        expires_at_ms: Set(expires),
        admission: Set("indexed".into()),
        deleted_at_ms: Set(None),
        created_at_ms: Set(1),
        updated_at_ms: Set(1),
    }
    .insert(&store.db)
    .await
    .unwrap();
    document::ActiveModel {
        document_id: Set(native_ids::fixture_source_id(&(source_id, "index"))),
        actor_id: Set(original.actor_id),
        device_ref: Set(original.device_ref),
        source_kind: Set("history".into()),
        source_id: Set(known[0].source_id.clone()),
        history_id: Set(Some(desk_agent_data_store::source_rows::history(
            &known[0].source_id,
        ))),
        source_revision: Set(1),
        corpus_generation: Set(1),
        root_conversation_id: Set(original.root_conversation_id),
        conversation_id: Set(original.conversation_id),
        fragment_index: Set(0),
        byte_start: Set(0),
        byte_end: Set(body.len() as i32),
        token_count: Set(3),
        policy_revision: Set(1),
        partial: Set(false),
        expires_at_ms: Set(Some(expires)),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    known[0].source_id.clone()
}

#[tokio::test]
async fn forgetting_a_fact_restricts_its_evidence_but_owner_can_still_view_the_original_chat() {
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    let store = setup().await;
    let (memory_id, source_id, _) = seed(&store, 1, "A").await;
    let original_id = seed_original_history(&store, &source_id).await;
    let policy = AgentDataPolicy::default();
    let before = store
        .owner_source(1, &original_id, &policy, 1000)
        .await
        .unwrap();
    assert_eq!(before.availability, SourceAvailability::Available);
    assert_eq!(before.content.as_deref(), Some("I prefer Chinese"));
    assert!(before.locator.is_some());
    let linked = store
        .owner_source(1, &source_id, &policy, 1000)
        .await
        .unwrap();
    assert_eq!(linked.availability, SourceAvailability::Available);
    assert_eq!(linked.source_id, source_id);
    assert_eq!(linked.locator, before.locator);
    // The model reads only the excerpt, but is told the original chat is
    // still there to search.
    let excerpt =
        super::super::owner_source::memory_source_on(&store.db, "1", &source_id, &policy, 1000)
            .await
            .unwrap();
    assert_eq!(excerpt.availability, SourceAvailability::EvidenceOnly);
    assert!(excerpt.locator.is_none());
    assert_eq!(excerpt.notice.as_deref(), Some("original_history_retained"));

    store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id,
                expected_revision: 1,
                operation_id: "forget-keep-chat".into(),
            },
            &policy,
            1001,
        )
        .await
        .unwrap();
    let original = store
        .owner_source(1, &original_id, &policy, 1002)
        .await
        .unwrap();
    assert_eq!(original.availability, SourceAvailability::Available);
    assert_eq!(original.content, before.content);
    let evidence = store
        .owner_source(1, &source_id, &policy, 1002)
        .await
        .unwrap();
    assert_eq!(evidence.availability, SourceAvailability::Available);
    assert_eq!(evidence.content, before.content);
    assert_eq!(
        evidence.notice.as_deref(),
        Some("memory_forgotten_original_kept")
    );
    assert_eq!(
        super::super::owner_source::memory_source_on(&store.db, "1", &source_id, &policy, 1002)
            .await
            .unwrap()
            .availability,
        SourceAvailability::Unavailable
    );
    // Clearing the forgotten evidence body must not restore it, nor lose the
    // independently retained original chat's exact native navigation identity.
    evidence::Entity::update_many()
        .col_expr(evidence::Column::Body, sea_orm::sea_query::Expr::value(""))
        .col_expr(
            evidence::Column::BodyClearedAtMs,
            sea_orm::sea_query::Expr::value(Some(1002_i64)),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .exec(&store.db)
        .await
        .unwrap();
    let removed = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let original = store
        .owner_source(1, &source_id, &policy, 1003)
        .await
        .unwrap();
    assert_eq!(original.availability, SourceAvailability::Available);
    assert_eq!(original.locator, before.locator);
    assert_eq!(original.content, before.content);
    assert_eq!(
        evidence::Entity::find()
            .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        removed
    );
    assert!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1003)
            .await
            .unwrap()
            .memories
            .is_empty()
    );
    assert_eq!(
        store
            .owner_source(1, &source_id, &policy, 100 * 86_400_000)
            .await
            .unwrap()
            .availability,
        SourceAvailability::Unavailable
    );
}

#[tokio::test]
async fn a_deleted_original_chat_leaves_the_excerpt_marked_unavailable() {
    use crate::entity::agent_history as history;
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    let store = setup().await;
    let (_, source_id, _) = seed(&store, 1, "A").await;
    seed_original_history(&store, &source_id).await;
    history::Entity::update_many()
        .col_expr(
            history::Column::DeletedAtMs,
            sea_orm::sea_query::Expr::value(999_i64),
        )
        .exec(&store.db)
        .await
        .unwrap();
    let excerpt = super::super::owner_source::memory_source_on(
        &store.db,
        "1",
        &source_id,
        &AgentDataPolicy::default(),
        1000,
    )
    .await
    .unwrap();
    assert_eq!(excerpt.availability, SourceAvailability::EvidenceOnly);
    assert_eq!(excerpt.content.as_deref(), Some("I prefer Chinese"));
    assert_eq!(
        excerpt.notice.as_deref(),
        Some("original_fragment_unavailable")
    );
}

#[tokio::test]
async fn independent_fact_evidence_outlives_the_original_history_retention() {
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    let store = setup().await;
    let (_, source_id, _) = seed(&store, 1, "A").await;
    let original_id = seed_original_history(&store, &source_id).await;
    let policy = AgentDataPolicy::default();
    let now = 100 * 86_400_000;
    assert_eq!(
        store
            .owner_source(1, &original_id, &policy, now)
            .await
            .unwrap()
            .availability,
        SourceAvailability::Unavailable
    );
    let evidence = store
        .owner_source(1, &source_id, &policy, now)
        .await
        .unwrap();
    assert_eq!(evidence.availability, SourceAvailability::EvidenceOnly);
    assert_eq!(evidence.content.as_deref(), Some("I prefer Chinese"));
    assert_eq!(evidence.notice.as_deref(), Some("original_history_expired"));
    assert_eq!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, now)
            .await
            .unwrap()
            .memories
            .len(),
        1
    );
}

#[tokio::test]
async fn source_statement_timezone_does_not_follow_later_file_settings() {
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    let store = setup().await;
    let (_, source_id, origin_id) = seed(&store, 1, "timezone").await;
    origin::Entity::update_many()
        .col_expr(
            origin::Column::StatementTimezone,
            sea_orm::sea_query::Expr::value("Asia/Shanghai"),
        )
        .filter(origin::Column::Id.eq(origin_id))
        .exec(&store.db)
        .await
        .unwrap();
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::StatementTimezone,
            sea_orm::sea_query::Expr::value("Asia/Shanghai"),
        )
        .filter(
            evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(
                source_id.as_str(),
            )),
        )
        .exec(&store.db)
        .await
        .unwrap();
    rebuild_evidence_proof(&store, &source_id).await;
    let policy = AgentDataPolicy::default();
    let settings = store.settings(1, &policy).await.unwrap();
    store
        .update_settings(
            1,
            &AgentDataSettingsUpdate {
                expected_revision: settings.revision,
                automatic_memory_enabled: true,
                model_history_search_enabled: true,

                explanation_version: 1,
            },
            &policy,
        )
        .await
        .unwrap();
    let source = store
        .owner_source(1, &source_id, &policy, 1000)
        .await
        .unwrap();
    assert_eq!(source.availability, SourceAvailability::EvidenceOnly);
    assert_eq!(source.statement_timezone.as_deref(), Some("Asia/Shanghai"));
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::StatementTimezone,
            sea_orm::sea_query::Expr::value("Unknown/Timezone"),
        )
        .filter(
            evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(
                source_id.as_str(),
            )),
        )
        .exec(&store.db)
        .await
        .unwrap();
    let unavailable = store
        .owner_source(1, &source_id, &policy, 1001)
        .await
        .unwrap();
    assert_eq!(unavailable.availability, SourceAvailability::Unavailable);
    assert!(unavailable.statement_timezone.is_none());
    assert!(unavailable.content.is_none());
}

#[tokio::test]
async fn invalid_retention_proof_hides_the_fact_without_blocking_owner_deletion() {
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    let store = setup().await;
    let (memory_id, source_id, _) = seed(&store, 1, "invalid-proof").await;
    let policy = AgentDataPolicy::default();
    assert_eq!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .len(),
        1
    );
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::RetentionProofJson,
            sea_orm::sea_query::Expr::value("{}"),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .exec(&store.db)
        .await
        .unwrap();
    assert!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .is_empty()
    );
    assert_eq!(
        store
            .owner_source(1, &source_id, &policy, 1000)
            .await
            .unwrap()
            .availability,
        SourceAvailability::Unavailable
    );
    assert_eq!(
        store
            .forget_memory(
                1,
                &MemoryDeleteRequest {
                    memory_id,
                    expected_revision: 1,
                    operation_id: "delete-invalid-proof".into()
                },
                &policy,
                1001
            )
            .await
            .unwrap()
            .outcome,
        DataControlOutcome::Applied
    );
}

#[tokio::test]
async fn rewritten_evidence_cannot_rebind_the_original_input() {
    let store = setup().await;
    let (_, source_id, origin_id) = seed(&store, 1, "original-binding").await;
    let policy = AgentDataPolicy::default();
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::Body,
            sea_orm::sea_query::Expr::value("Invented source"),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .exec(&store.db)
        .await
        .unwrap();
    assert!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .is_empty()
    );
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::Body,
            sea_orm::sea_query::Expr::value("I prefer Chinese"),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .exec(&store.db)
        .await
        .unwrap();
    assert_eq!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .len(),
        1
    );
    origin::Entity::update_many()
        .col_expr(
            origin::Column::AcceptedInputSeq,
            sea_orm::sea_query::Expr::value(99_i64),
        )
        .filter(origin::Column::Id.eq(origin_id))
        .exec(&store.db)
        .await
        .unwrap();
    assert!(
        store
            .memories(1, &MemoryListRequest::default(), &policy, 1000)
            .await
            .unwrap()
            .memories
            .is_empty()
    );
}

// These fixtures add canonical metadata to already-retained source graphs. They
// do not represent a native extraction authorization or a production write.
#[tokio::test]
async fn owner_original_navigation_requires_the_exact_declared_version_and_live_source() {
    use crate::entity::agent_history as history;
    use desk_agent_protocol::ai_agent::source::SourceAvailability;
    for variant in 0..3 {
        let store = setup().await;
        let (_, source_id, origin_id) = seed(&store, 1, &format!("owner-source-{variant}")).await;
        let original = seed_original_history(&store, &source_id).await;
        match variant {
            0 => {
                history::Entity::update_many()
                    .col_expr(
                        history::Column::Revision,
                        sea_orm::sea_query::Expr::value(2_i64),
                    )
                    .filter(
                        history::Column::Id
                            .eq(desk_agent_data_store::source_rows::history(&original)),
                    )
                    .exec(&store.db)
                    .await
                    .unwrap();
            }
            1 => {
                origin::Entity::update_many()
                    .col_expr(
                        origin::Column::DeletedAtMs,
                        sea_orm::sea_query::Expr::value(Some(999_i64)),
                    )
                    .filter(origin::Column::Id.eq(origin_id))
                    .exec(&store.db)
                    .await
                    .unwrap();
            }
            _ => {
                evidence::Entity::update_many()
                    .col_expr(
                        evidence::Column::ForgetSourcesJson,
                        sea_orm::sea_query::Expr::value("[]"),
                    )
                    .filter(
                        evidence::Column::Id
                            .eq(desk_agent_data_store::source_rows::memory(&source_id)),
                    )
                    .exec(&store.db)
                    .await
                    .unwrap();
            }
        }
        let result = store
            .owner_source(1, &source_id, &AgentDataPolicy::default(), 1000)
            .await
            .unwrap();
        assert!(result.locator.is_none());
        assert_eq!(
            result.availability,
            if variant < 1 {
                SourceAvailability::EvidenceOnly
            } else {
                SourceAvailability::Unavailable
            }
        );
    }
}

#[tokio::test]
async fn retained_memory_with_more_than_eight_sources_remains_readable_and_forgettable_after_lowering_limits()
 {
    use desk_agent_protocol::ai_agent::memory::MemoryUsePurpose;
    use desk_diagnose_core::ai_agent::data_control::CurrentMemoryUse;
    let store = setup().await;
    let (memory_id, source_id, _) = seed(&store, 1, "many-sources").await;
    let original = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    for index in 1..12 {
        let id = native_ids::fixture_memory_source_id(&("many-sources", index));
        let mut active: evidence::ActiveModel = original.clone().into();
        active.id = Set(desk_agent_data_store::source_rows::memory(&id));
        active.insert(&store.db).await.unwrap();
        rebuild_evidence_proof(&store, &id).await;
    }
    let mut policy = AgentDataPolicy::default();
    policy.limits.memory.source_refs = 1;
    let listed = store
        .memories(1, &MemoryListRequest::default(), &policy, 1000)
        .await
        .unwrap();
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].source_ids.len(), 12);
    let reference = CurrentMemoryUse {
        memory_id: memory_id.clone(),
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    };
    let sources =
        super::super::model_sources::memory_sources_on(&store.db, "1", "", &reference, 1000)
            .await
            .unwrap();
    assert_eq!(sources.0.len(), 12);
    let historical = CurrentMemoryUse {
        purpose: MemoryUsePurpose::HistoricalReference,
        ..reference
    };
    let retained =
        super::super::model_sources::memory_sources_on(&store.db, "1", "", &historical, 1000)
            .await
            .unwrap();
    assert_eq!(retained.0.len(), 12);
    assert!(
        super::super::model_sources::memory_sources_on(&store.db, "2", "", &historical, 1000)
            .await
            .is_err()
    );
    let request = MemoryDeleteRequest {
        memory_id: memory_id.clone(),
        expected_revision: 1,
        operation_id: "forget-many-sources".into(),
    };
    let result = store
        .forget_memory(1, &request, &policy, 1000)
        .await
        .unwrap();
    assert_eq!(result.outcome, DataControlOutcome::Applied);
    assert_eq!(
        evidence::Entity::find()
            .filter(evidence::Column::MemoryId.eq(&memory_id))
            .filter(evidence::Column::RevokedAtMs.eq(1000))
            .count(&store.db)
            .await
            .unwrap(),
        12
    );
    assert_eq!(
        store
            .forget_memory(1, &request, &policy, 1001)
            .await
            .unwrap()
            .outcome,
        DataControlOutcome::AlreadyApplied
    );
}

#[tokio::test]
async fn memory_window_opens_its_exact_original_even_with_an_identical_sibling() {
    use crate::entity::agent_history as history;
    use desk_agent_protocol::ai_agent::history_window::{
        AgentHistoryWindowRequest, AgentHistoryWindowView,
    };
    use sea_orm::{ActiveModelTrait, Set};
    let store = setup().await;
    let (_, source_id, _) = seed(&store, 1, "window-original").await;
    let original_id = seed_original_history(&store, &source_id).await;
    let original = history::Entity::find()
        .filter(history::Column::Id.eq(desk_agent_data_store::source_rows::history(&original_id)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    // Same conversation, body, fragment and time: only the source id differs.
    let mut sibling: history::ActiveModel = original.clone().into();
    sibling.id = sea_orm::ActiveValue::NotSet;
    sibling.native_id = Set("sibling-message".into());
    sibling.insert(&store.db).await.unwrap();
    let window = super::super::owner_window::read_on(
        &store.db,
        "1",
        &AgentHistoryWindowRequest {
            source_id: source_id.clone(),
            revision: 1,
            view: AgentHistoryWindowView::Context,
            cursor: None,
        },
        &AgentDataPolicy::default(),
        1000,
    )
    .await
    .unwrap();
    assert_eq!(window.anchor_source_id, original_id);
}

#[tokio::test]
async fn forgetting_one_memory_keeps_sibling_memories_from_same_turn_readable() {
    use crate::entity::agent_source_suppression as suppression;
    use desk_agent_protocol::ai_agent::memory::MemoryUsePurpose;
    use desk_diagnose_core::ai_agent::data_control::CurrentMemoryUse;
    let store = setup().await;
    let (mem_a, source_a, origin_a) = seed(&store, 1, "sibling-a").await;
    let (mem_b, source_b, _) = seed(&store, 1, "sibling-b").await;
    let evidence_a = evidence::Entity::find()
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_a)))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let shared_known: Vec<KnownMemorySource> =
        serde_json::from_str(&evidence_a.known_sources_json).unwrap();
    let shared_history = shared_known[0].clone();
    let shared_origin = origin::Entity::find_by_id(origin_a)
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    fact::Entity::update_many()
        .col_expr(
            fact::Column::AcceptedInputSeq,
            sea_orm::sea_query::Expr::value(shared_origin.accepted_input_seq),
        )
        .filter(fact::Column::MemoryId.eq(&mem_b))
        .exec(&store.db)
        .await
        .unwrap();
    fact_revision::Entity::update_many()
        .col_expr(
            fact_revision::Column::AcceptedInputSeq,
            sea_orm::sea_query::Expr::value(shared_origin.accepted_input_seq),
        )
        .filter(fact_revision::Column::MemoryId.eq(&mem_b))
        .exec(&store.db)
        .await
        .unwrap();
    evidence::Entity::update_many()
        .col_expr(
            evidence::Column::OriginId,
            sea_orm::sea_query::Expr::value(origin_a),
        )
        .col_expr(
            evidence::Column::KnownSourcesJson,
            sea_orm::sea_query::Expr::value(evidence_a.known_sources_json.clone()),
        )
        .col_expr(
            evidence::Column::ForgetSourcesJson,
            sea_orm::sea_query::Expr::value(evidence_a.forget_sources_json.clone()),
        )
        .filter(evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(&source_b)))
        .exec(&store.db)
        .await
        .unwrap();
    rebuild_evidence_proof(&store, &source_b).await;

    let policy = AgentDataPolicy::default();
    store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id: mem_a.clone(),
                expected_revision: 1,
                operation_id: "forget-sibling-a".into(),
            },
            &policy,
            1000,
        )
        .await
        .unwrap();

    let suppressed = suppression::Entity::find().all(&store.db).await.unwrap();
    assert_eq!(suppressed.len(), 1);
    assert_eq!(suppressed[0].source_id, source_a);
    assert_ne!(suppressed[0].source_id, shared_history.source_id);

    let listed = store
        .memories(1, &MemoryListRequest::default(), &policy, 1001)
        .await
        .unwrap();
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].memory_id, mem_b);

    let ref_a = CurrentMemoryUse {
        memory_id: mem_a,
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    };
    let ref_b = CurrentMemoryUse {
        memory_id: mem_b,
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    };
    assert!(
        super::super::model_sources::memory_sources_on(&store.db, "1", "", &ref_a, 1001)
            .await
            .is_err()
    );
    let sources_b =
        super::super::model_sources::memory_sources_on(&store.db, "1", "", &ref_b, 1001)
            .await
            .unwrap();
    assert_eq!(sources_b.0.len(), 1);

    // Pre-upgrade databases may still hold a legacy src_h* suppression row;
    // active sibling memories referencing that history fragment must stay readable.
    suppression::ActiveModel {
        actor_id: Set("1".into()),
        source_id: Set(shared_history.source_id),
        source_revision: Set(shared_history.revision as i64),
        origin_id: Set(shared_history.origin_id),
        cutoff_input_seq: Set(10),
        control_generation: Set(2),
        created_at_ms: Set(1002),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();
    let listed_after_legacy = store
        .memories(1, &MemoryListRequest::default(), &policy, 1003)
        .await
        .unwrap();
    assert_eq!(listed_after_legacy.memories.len(), 1);
    assert_eq!(listed_after_legacy.memories[0].memory_id, ref_b.memory_id);
    assert_eq!(
        super::super::model_sources::memory_sources_on(&store.db, "1", "", &ref_b, 1003)
            .await
            .unwrap()
            .0
            .len(),
        1
    );
}

#[tokio::test]
async fn memory_list_reports_quota_for_fresh_actors_skips_body_cleared_stubs_and_gc_reclaims() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();

    // Fresh account has no agent_quota row; read path returns 0 usage without inserting one.
    let fresh = store
        .memories(1, &MemoryListRequest::default(), &policy, 1_000)
        .await
        .unwrap();
    let fresh_quota = fresh.quota.expect("quota populated on list");
    assert_eq!(fresh_quota.used_records, 0);
    assert_eq!(fresh_quota.used_body_bytes, 0);
    assert_eq!(fresh_quota.active_records, 0);
    assert_eq!(fresh_quota.pending_cleanup_records, 0);
    assert_eq!(fresh_quota.idle_ttl_days, policy.memory_idle_ttl_days);
    assert_eq!(
        crate::entity::agent_quota::Entity::find()
            .filter(crate::entity::agent_quota::Column::ActorId.eq("1"))
            .one(&store.db)
            .await
            .unwrap(),
        None
    );

    let (mem_a, _, _) = seed(&store, 1, "Q-A").await;
    let (mem_b, _, _) = seed(&store, 1, "Q-B").await;
    // Mark mem_a forgotten so pending_cleanup_records becomes 1 while used_records stays 2 until GC.
    store
        .forget_memory(
            1,
            &MemoryDeleteRequest {
                memory_id: mem_a.clone(),
                expected_revision: 1,
                operation_id: "forget-qa".into(),
            },
            &policy,
            2_000,
        )
        .await
        .unwrap();

    // Inject a body-cleared superseded stub to verify list_on(include_superseded=true) filters it out.
    let stub_id = native_ids::stable(Kind::Memory, &("1", "Q-Stub"));
    fact::ActiveModel {
        memory_id: Set(stub_id.clone()),
        actor_id: Set("1".into()),
        scope_key: Set("personal".into()),
        device_ref: Set(String::new()),
        summary: Set(String::new()),
        body: Set(String::new()),
        context: Set(None),
        revision: Set(1),
        state_generation: Set(3),
        status: Set("superseded".into()),
        accepted_input_seq: Set(2),
        observed_at_ms: Set(1),
        updated_at_ms: Set(1),
        last_accessed_at_ms: Set(1),
        valid_from_ms: Set(1),
        valid_until_ms: Set(Some(1_500)),
        ..Default::default()
    }
    .insert(&store.db)
    .await
    .unwrap();

    let listed = store
        .memories(
            1,
            &MemoryListRequest {
                include_superseded: true,
                ..Default::default()
            },
            &policy,
            2_500,
        )
        .await
        .unwrap();
    assert_eq!(listed.memories.len(), 1);
    assert_eq!(listed.memories[0].memory_id, mem_b);
    let q_mid = listed.quota.unwrap();
    assert_eq!(q_mid.used_records, 2);
    assert_eq!(q_mid.active_records, 1);
    assert_eq!(q_mid.pending_cleanup_records, 1);

    // Scheduled GC reclaims the forgotten memory and unpinned stub cleanly at now=3000 (not idle-expiring active mem_b).
    super::super::output_archive::gc::collect_actor(&store.db, 3_000, 10)
        .await
        .unwrap();
    let after = store
        .memories(1, &MemoryListRequest::default(), &policy, 3_500)
        .await
        .unwrap();
    let q_after = after.quota.unwrap();
    assert_eq!(q_after.used_records, 1);
    assert_eq!(q_after.active_records, 1);
    assert_eq!(q_after.pending_cleanup_records, 0);
    assert!(
        fact::Entity::find()
            .filter(fact::Column::MemoryId.eq(&mem_a))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        fact::Entity::find()
            .filter(fact::Column::MemoryId.eq(&stub_id))
            .one(&store.db)
            .await
            .unwrap()
            .is_none()
    );
}
