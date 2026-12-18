use super::super::{current_memory as current, current_native, projection};
use super::*;
use crate::entity::{
    agent_data_authorization as authorization, agent_memory as fact,
    agent_memory_source as evidence, agent_origin as origin,
    agent_read_projection as projection_row, agent_session, model_egress_receipt as native,
};
use desk_agent_protocol::{ai_agent::source::SourceUsePolicy, data_lineage::DestinationIdentity};
use desk_diagnose_core::{
    ai_agent::{current_memory::CurrentMemoryPayload, read_projection::ReadProjectionKind},
    session::PersistedAgentSession,
};
use sea_orm::{PaginatorTrait, sea_query::Expr};

mod native_send;
mod request_manifest;
mod selected_devices;

// Real owner/device/source and running-session graphs before the first native
// model send. Preparing this block must never itself create a native send grant.
struct Fixture {
    store: TestStore,
    session: Box<PersistedAgentSession>,
    destination: DestinationIdentity,
}
impl Fixture {
    async fn new(label: &str) -> Self {
        let (store, _, proof, _) = super::model_gate::fixture(label).await;
        let row = agent_session::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        Self {
            store,
            session: Box::new(PersistedAgentSession::decode_json(&row.state_json).unwrap()),
            destination: proof.source_envelope.allowed_destinations[0].clone(),
        }
    }
}

/// This fixture CAS retains the original actor/version/lease. It publishes the
/// already stored preparation into a real session; it is not a new read grant.
async fn ready_request(
    label: &str,
) -> (
    Fixture,
    desk_diagnose_core::seam::ModelRequest,
    Box<desk_diagnose_core::ai_agent::read_projection::ReadProjectionProof>,
) {
    ready_request_for(Fixture::new(label).await).await
}

async fn ready_request_for(
    mut fixture: Fixture,
) -> (
    Fixture,
    desk_diagnose_core::seam::ModelRequest,
    Box<desk_diagnose_core::ai_agent::read_projection::ReadProjectionProof>,
) {
    let memory_host =
        crate::agent_session_store::SignalAgentSessionStore::new(fixture.store.db.clone())
            .with_client_metadata(
                None,
                desk_diagnose_core::session::AgentSessionSurface::AiAgent,
            );
    let block = desk_diagnose_core::seam::SessionSeam::memory(&memory_host)
        .unwrap()
        .current_memories(
            &fixture.session,
            &fixture.destination,
            "actual-current-send",
            8192,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
    let usage = block.uses[0].clone();
    let envelope = block.source_envelopes[0].clone();
    let content = CurrentMemoryPayload::new(
        block.memory_state_generation,
        block.has_more,
        block.summaries,
    )
    .encode(8192, jiff::Timestamp::now().as_millisecond() as u64)
    .unwrap()
    .unwrap();
    let mut message = desk_diagnose_core::chat::ChatMessage::text(
        "actual-current-memory",
        desk_diagnose_core::chat::ChatRole::User,
        content,
    );
    message.data_envelope = Some(envelope.clone());
    let data = fixture.session.agent_data.as_mut().unwrap();
    data.current_memories = usage.memories.clone();
    data.read_uses
        .push(usage.reference(ReadProjectionKind::CurrentMemories));
    let previous = fixture.session.version;
    fixture.session.version += 1;
    let changed = agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::Version,
            Expr::value(fixture.session.version),
        )
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(fixture.session.encode_json_for_storage().unwrap()),
        )
        .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
        .filter(agent_session::Column::ActorId.eq(&fixture.session.actor_id))
        .filter(agent_session::Column::Version.eq(previous))
        .filter(agent_session::Column::LeaseToken.eq(signed(fixture.session.lease_token).unwrap()))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    assert_eq!(changed.rows_affected, 1);
    let data = fixture.session.agent_data.as_ref().unwrap();
    let mut request = desk_diagnose_core::seam::ModelRequest::text_only(
        vec![message],
        desk_diagnose_core::prompt::ResponseFormatSpec::None,
    );
    request.context_conversation_id = Some(fixture.session.conversation_id.clone());
    request.agent_data = Some(Box::new(
        desk_diagnose_core::ai_agent::seam::AgentModelDataManifest {
            actor_id: fixture.session.actor_id.clone(),
            conversation_id: fixture.session.conversation_id.clone(),
            source_device_ref: data.source_device_ref.clone(),
            request_memory_device_refs: data.request_memory_devices().to_vec(),
            session_version: fixture.session.version,
            lease_token: fixture.session.lease_token,
            input_revision: fixture.session.input_revision,
            actor_input_seq: data.current_actor_input_seq,
            retrieval_episode_id: data.retrieval_budget.episode_id.clone(),
            task_id: data.retrieval_task_id.clone(),
            policy_revision: usage.policy_revision,

            memory_state_generation: data.memory_state_generation,
            control_generation: data.control_generation,
            selected_envelopes: vec![desk_diagnose_core::ai_agent::seam::SelectedAgentEnvelope {
                envelope_id: envelope.envelope_id,
            }],
            read_projection_ids: vec![usage.projection_id.clone()],
            current_memories: usage.memories.clone(),
        },
    ));
    request
        .agent_data
        .as_ref()
        .unwrap()
        .validate_for(&fixture.session, &request)
        .unwrap();
    let expected = request.agent_data.take().unwrap();
    let host = crate::agent_session_store::SignalAgentSessionStore::new(fixture.store.db.clone());
    let generated = desk_diagnose_core::seam::SessionSeam::agent_data_request_manifest(
        &host,
        &fixture.session,
        &request,
        jiff::Timestamp::now().as_millisecond() as u64,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&generated, expected.as_ref());
    request.agent_data = Some(Box::new(generated));
    let stored = projection::load_on(
        &fixture.store.db,
        &fixture.session.actor_id,
        &usage.projection_id,
    )
    .await
    .unwrap()
    .unwrap();
    (fixture, request, stored.proof)
}

#[tokio::test]
async fn real_running_session_prepares_exact_current_facts_without_creating_or_consuming_a_native_send()
 {
    let mut fixture = Fixture::new("current-native-valid").await;
    fixture
        .session
        .agent_data
        .as_mut()
        .unwrap()
        .retrieval_budget
        .limits
        .unused_projection_ttl_ms = 10_000;
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(fixture.session.encode_json_for_storage().unwrap()),
        )
        .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let host = crate::agent_session_store::SignalAgentSessionStore::new(fixture.store.db.clone())
        .with_client_metadata(
            None,
            desk_diagnose_core::session::AgentSessionSurface::AiAgent,
        );
    let port = desk_diagnose_core::seam::SessionSeam::memory(&host).unwrap();
    let before = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let original = agent_session::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let calls = native::Entity::find()
        .count(&fixture.store.db)
        .await
        .unwrap();
    let grants = authorization::Entity::find()
        .count(&fixture.store.db)
        .await
        .unwrap();
    let first = port
        .current_memories(
            &fixture.session,
            &fixture.destination,
            "preparation-A",
            8192,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
    assert_eq!(first.summaries.len(), 1);
    assert_eq!(first.source_envelopes.len(), 1);
    assert_eq!(first.uses.len(), 1);
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    let content = CurrentMemoryPayload::new(
        first.memory_state_generation,
        first.has_more,
        first.summaries.clone(),
    )
    .encode(8192, now)
    .unwrap()
    .unwrap();
    let row = projection_row::Entity::find()
        .filter(projection_row::Column::ProjectionId.eq(&first.uses[0].projection_id))
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let stored = projection::decode_row(row).unwrap();
    stored.proof.validate_cached_result(&content).unwrap();
    assert_eq!(
        stored.proof.unused_until_unix_ms,
        stored.proof.created_at_unix_ms + 10_000
    );
    assert_eq!(stored.proof.kind, ReadProjectionKind::CurrentMemories);
    assert_eq!(stored.proof.usage, first.uses[0]);
    assert_eq!(stored.proof.source_envelope, first.source_envelopes[0]);
    assert_eq!(stored.row.result_json.as_deref(), Some(content.as_str()));
    assert!(stored.row.first_consumed_at_ms.is_none());
    assert!(
        !fixture
            .session
            .agent_data
            .as_ref()
            .unwrap()
            .read_uses
            .contains(&first.uses[0].reference(ReadProjectionKind::CurrentMemories))
    );
    let charged = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(charged.metadata_bytes > before.metadata_bytes);
    let replay = port
        .current_memories(
            &fixture.session,
            &fixture.destination,
            "preparation-A",
            8192,
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .unwrap();
    assert_eq!(replay.summaries, first.summaries);
    assert_eq!(replay.has_more, first.has_more);
    assert_eq!(replay.source_envelopes, first.source_envelopes);
    assert_eq!(replay.uses, first.uses);
    assert_eq!(
        quota::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap(),
        charged
    );
    assert_eq!(
        agent_session::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap(),
        original
    );
    assert_eq!(
        native::Entity::find()
            .count(&fixture.store.db)
            .await
            .unwrap(),
        calls
    );
    assert_eq!(
        authorization::Entity::find()
            .count(&fixture.store.db)
            .await
            .unwrap(),
        grants
    );
}

#[tokio::test]
async fn current_fact_selection_omits_conflicted_expired_and_unfittable_facts_without_charging_for_empty_blocks()
 {
    for variant in 0..3 {
        let fixture = Fixture::new(&format!("current-native-omit-{variant}")).await;
        let id = &fixture
            .session
            .agent_data
            .as_ref()
            .unwrap()
            .current_memories[0]
            .memory_id;
        if variant == 0 {
            fact::Entity::update_many()
                .col_expr(fact::Column::Status, Expr::value("pending_conflict"))
                .filter(fact::Column::MemoryId.eq(id))
                .exec(&fixture.store.db)
                .await
                .unwrap();
        } else if variant == 1 {
            fact::Entity::update_many()
                .col_expr(fact::Column::ValidUntilMs, Expr::value(1_i64))
                .filter(fact::Column::MemoryId.eq(id))
                .exec(&fixture.store.db)
                .await
                .unwrap();
        }
        let before = quota::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap();
        let proofs = projection_row::Entity::find()
            .count(&fixture.store.db)
            .await
            .unwrap();
        let block = current::prepare(
            &fixture.store.db,
            &fixture.session,
            &fixture.destination,
            "omit-preparation",
            if variant == 2 { 128 } else { 8192 },
        )
        .await
        .unwrap();
        assert!(
            block.summaries.is_empty()
                && block.source_envelopes.is_empty()
                && block.uses.is_empty()
        );
        assert_eq!(
            projection_row::Entity::find()
                .count(&fixture.store.db)
                .await
                .unwrap(),
            proofs
        );
        assert_eq!(
            quota::Entity::find()
                .one(&fixture.store.db)
                .await
                .unwrap()
                .unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn a_source_policy_change_blocks_current_cache_replay_and_does_not_create_another_preparation()
 {
    let fixture = Fixture::new("current-native-policy").await;
    let block = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "policy-preparation",
        8192,
    )
    .await
    .unwrap();
    let source = evidence::Entity::find()
        .filter(
            evidence::Column::Id.eq(desk_agent_data_store::source_rows::memory(
                &block.uses[0].roots[0].source_id,
            )),
        )
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let original = origin::Entity::find()
        .filter(origin::Column::Id.eq(source.origin_id))
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let mut policy: SourceUsePolicy = serde_json::from_str(&original.policy_json).unwrap();
    policy.no_export = true;
    origin::Entity::update_many()
        .col_expr(
            origin::Column::PolicyJson,
            Expr::value(serde_json::to_string(&policy).unwrap()),
        )
        .filter(origin::Column::Id.eq(original.id))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let before = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let proofs = projection_row::Entity::find()
        .count(&fixture.store.db)
        .await
        .unwrap();
    let empty = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "policy-preparation",
        8192,
    )
    .await
    .unwrap();
    assert!(
        empty.summaries.is_empty() && empty.uses.is_empty() && empty.source_envelopes.is_empty(),
        "unexportable memory must be skipped without creating a new projection"
    );
    let access = super::model_sources::access(&fixture.store).await;
    let devices = fixture
        .session
        .agent_data
        .as_ref()
        .unwrap()
        .request_memory_devices()
        .iter()
        .cloned()
        .collect();
    assert!(
        super::super::model_sources::validate_memory_devices_on(
            &fixture.store.db,
            &fixture.session.actor_id,
            &devices,
            &block.uses[0],
            &access,
            &fixture.destination,
            &AgentDataPolicy::default(),
            jiff::Timestamp::now().as_millisecond() as u64,
        )
        .await
        .is_err(),
        "earlier cached projection must still fail live re-validation after no_export change"
    );
    assert_eq!(
        quota::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(
        projection_row::Entity::find()
            .count(&fixture.store.db)
            .await
            .unwrap(),
        proofs
    );
}

#[tokio::test]
async fn original_missing_consent_and_temporary_conversations_never_load_account_facts() {
    for temporary in [false, true] {
        let mut fixture = Fixture::new(&format!("current-native-disabled-{temporary}")).await;
        let data = fixture.session.agent_data.as_mut().unwrap();
        data.memory_access_scope = None;
        data.current_memories.clear();
        data.read_uses.clear();
        data.temporary = temporary;
        if temporary {
            data.history_access_scope = None;
        }
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(fixture.session.encode_json_for_storage().unwrap()),
            )
            .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
            .exec(&fixture.store.db)
            .await
            .unwrap();
        let before = quota::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap();
        let block = current::prepare(
            &fixture.store.db,
            &fixture.session,
            &fixture.destination,
            "no-original-consent",
            8192,
        )
        .await
        .unwrap();
        assert!(
            block.summaries.is_empty()
                && block.source_envelopes.is_empty()
                && block.uses.is_empty()
        );
        assert_eq!(
            quota::Entity::find()
                .one(&fixture.store.db)
                .await
                .unwrap()
                .unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn current_preparation_final_projection_failure_rolls_back_metadata_and_preserves_original_session()
 {
    let fixture = Fixture::new("current-native-rollback").await;
    let before = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let original = agent_session::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let proofs = projection_row::Entity::find()
        .count(&fixture.store.db)
        .await
        .unwrap();
    fixture.store.db.execute_unprepared("CREATE TRIGGER reject_current_memory BEFORE INSERT ON agent_read_projection BEGIN SELECT RAISE(ABORT, 'current-memory projection failure'); END").await.unwrap();
    assert!(
        current::prepare(
            &fixture.store.db,
            &fixture.session,
            &fixture.destination,
            "failed-current-preparation",
            8192
        )
        .await
        .is_err()
    );
    assert_eq!(
        quota::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert_eq!(
        projection_row::Entity::find()
            .count(&fixture.store.db)
            .await
            .unwrap(),
        proofs
    );
    assert_eq!(
        agent_session::Entity::find()
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap(),
        original
    );
}

#[tokio::test]
async fn current_preparation_fence_reselects_original_raw_json_and_never_renews_its_initial_lease_bound()
 {
    {
        let fixture = Fixture::new("current-native-raw-fence").await;
        let txn = fixture.store.db.begin().await.unwrap();
        let now = jiff::Timestamp::now().as_millisecond() as u64;
        let held = current_native::prepare_on(&txn, &fixture.session, now)
            .await
            .unwrap();
        let original = held.deadline;
        // Wall-clock adjustments do not change the original session authority.
        assert_eq!(held.finish_on(now - 82).await.unwrap(), original);
        assert!(held.finish_on(original).await.is_err());
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::LeaseDeadline,
                Expr::value(
                    sea_orm::prelude::DateTimeUtc::from_timestamp_millis(
                        (original + 60_000) as i64,
                    )
                    .unwrap()
                    .naive_utc(),
                ),
            )
            .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
            .exec(&txn)
            .await
            .unwrap();
        assert_eq!(
            held.finish_on(jiff::Timestamp::now().as_millisecond() as u64)
                .await
                .unwrap(),
            original
        );
        let row = agent_session::Entity::find()
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        agent_session::Entity::update_many()
            .col_expr(
                agent_session::Column::StateJson,
                Expr::value(format!(" {} ", row.state_json)),
            )
            .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
            .exec(&txn)
            .await
            .unwrap();
        assert!(
            held.finish_on(jiff::Timestamp::now().as_millisecond() as u64)
                .await
                .is_err()
        );
        txn.rollback().await.unwrap();
    }
}

#[tokio::test]
async fn history_retirement_fence_rejects_authority_changed_after_preparation() {
    for change_control in [false, true] {
        let fixture = Fixture::new(&format!("history-retirement-late-{change_control}")).await;
        let before = quota::Entity::find().one(&fixture.store.db).await.unwrap();
        let txn = fixture.store.db.begin().await.unwrap();
        let now = jiff::Timestamp::now().as_millisecond() as u64;
        let fence = desk_diagnose_core::future::send_phase(|| {
            current_native::prepare_on(&txn, &fixture.session, now)
        })
        .await
        .unwrap();
        let runtime = runtime_on(&txn, &fixture.session.actor_id).await.unwrap();
        let (column, value) = if change_control {
            (
                runtime::Column::ControlGeneration,
                runtime.control_generation + 1,
            )
        } else {
            (
                runtime::Column::MemoryStateGeneration,
                runtime.memory_state_generation + 1,
            )
        };
        runtime::Entity::update_many()
            .col_expr(column, Expr::value(value))
            .filter(runtime::Column::Id.eq(runtime.id))
            .exec(&txn)
            .await
            .unwrap();
        assert!(
            fence
                .finish_on(jiff::Timestamp::now().as_millisecond() as u64)
                .await
                .is_err()
        );
        txn.rollback().await.unwrap();
        assert_eq!(
            quota::Entity::find().one(&fixture.store.db).await.unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn history_retirement_fence_rejects_generations_moving_backwards() {
    let mut fixture = Fixture::new("history-retirement-backwards").await;
    let data = fixture.session.agent_data.as_mut().unwrap();
    data.memory_state_generation += 1;
    data.control_generation += 1;
    agent_session::Entity::update_many()
        .col_expr(
            agent_session::Column::StateJson,
            Expr::value(fixture.session.encode_json_for_storage().unwrap()),
        )
        .filter(agent_session::Column::ConversationId.eq(&fixture.session.conversation_id))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let before = quota::Entity::find().one(&fixture.store.db).await.unwrap();
    let txn = fixture.store.db.begin().await.unwrap();
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    assert!(
        current_native::prepare_on(&txn, &fixture.session, now,)
            .await
            .is_err()
    );
    txn.rollback().await.unwrap();
    assert_eq!(
        quota::Entity::find().one(&fixture.store.db).await.unwrap(),
        before
    );
}

#[tokio::test]
async fn current_memory_read_deadline_does_not_become_answer_retention_deadline() {
    let (fixture, _, original) = ready_request("current-memory-answer-lifetime").await;
    let mut proof = original.as_ref().clone();
    let natural = proof.created_at_unix_ms + 3_600_000;
    proof.usage.expires_at_unix_ms = Some(natural);
    proof.source_envelope.retention.expires_at_unix_ms = Some(natural);
    proof.validate().unwrap();
    let view = desk_diagnose_core::ai_agent::retained_copy::OwnerHistoryReadValidation::for_prepared_projection(&proof).unwrap();
    let copy =
        super::super::owner_copy::inspect_on(&fixture.store.db, &view, proof.created_at_unix_ms)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        proof.source_envelope.retention.expires_at_unix_ms,
        Some(natural)
    );
    assert_eq!(copy.policy.content_hard_expires_at_unix_ms, None);
}

#[tokio::test]
async fn current_memory_preparation_accepts_platform_capacity_above_the_old_fixed_limit() {
    let fixture = Fixture::new("current-platform-capacity").await;
    let block = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "platform-capacity",
        64 * 1024,
    )
    .await
    .unwrap();
    assert!(!block.summaries.is_empty());
    let content = CurrentMemoryPayload::new(
        block.memory_state_generation,
        block.has_more,
        block.summaries,
    )
    .encode(64 * 1024, jiff::Timestamp::now().as_millisecond() as u64)
    .unwrap()
    .unwrap();
    let proof = projection::load_on(
        &fixture.store.db,
        &fixture.session.actor_id,
        &block.uses[0].projection_id,
    )
    .await
    .unwrap()
    .unwrap();
    proof.proof.validate_cached_result(&content).unwrap();
}

#[tokio::test]
async fn current_memories_order_by_last_accessed_desc_without_advancing_last_accessed_itself() {
    let fixture = Fixture::new("current-last-accessed-order").await;
    let m1 = fixture
        .session
        .agent_data
        .as_ref()
        .unwrap()
        .current_memories[0]
        .memory_id
        .clone();
    let (m2, _, _) = super::memory_read::seed_at_generation(
        &fixture.store,
        1,
        "accessed-m2",
        "Prefer Chinese for accessed-m2",
    )
    .await;
    let (m3, _, _) = super::memory_read::seed_at_generation(
        &fixture.store,
        1,
        "accessed-m3",
        "Prefer Chinese for accessed-m3",
    )
    .await;
    for (id, accessed) in [(&m1, 100_i64), (&m2, 500_i64), (&m3, 300_i64)] {
        fact::Entity::update_many()
            .col_expr(fact::Column::LastAccessedAtMs, Expr::value(accessed))
            .filter(fact::Column::MemoryId.eq(id))
            .exec(&fixture.store.db)
            .await
            .unwrap();
    }

    let first = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "accessed-order-1",
        12 * 1024,
    )
    .await
    .unwrap();
    assert_eq!(
        first
            .summaries
            .iter()
            .map(|item| item.memory_id.as_str())
            .collect::<Vec<_>>(),
        vec![m2.as_str(), m3.as_str(), m1.as_str()]
    );
    // Preparing CurrentMemories must not modify last_accessed_at_ms.
    for (id, expected) in [(&m1, 100_i64), (&m2, 500_i64), (&m3, 300_i64)] {
        let row = fact::Entity::find()
            .filter(fact::Column::MemoryId.eq(id))
            .one(&fixture.store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.last_accessed_at_ms, expected);
    }

    // Promoting m1 (now higher than 500) puts m1 first on the next current::prepare.
    fact::Entity::update_many()
        .col_expr(fact::Column::LastAccessedAtMs, Expr::value(900_i64))
        .filter(fact::Column::MemoryId.eq(&m1))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let second = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "accessed-order-2",
        12 * 1024,
    )
    .await
    .unwrap();
    assert_eq!(
        second
            .summaries
            .iter()
            .map(|item| item.memory_id.as_str())
            .collect::<Vec<_>>(),
        vec![m1.as_str(), m2.as_str(), m3.as_str()]
    );
}

#[tokio::test]
async fn expired_unused_current_memories_gc_preserves_unconsumed_tool_projections() {
    let fixture = Fixture::new("current-unused-gc").await;
    let m1 = fixture
        .session
        .agent_data
        .as_ref()
        .unwrap()
        .current_memories[0]
        .memory_id
        .clone();
    fact::Entity::update_many()
        .col_expr(
            fact::Column::LastAccessedAtMs,
            Expr::value(jiff::Timestamp::now().as_millisecond()),
        )
        .filter(fact::Column::MemoryId.eq(&m1))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let block = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "unused-current-gc",
        8192,
    )
    .await
    .unwrap();
    let current_id = block.uses[0].projection_id.clone();
    let mut tool_proof = super::projection::proof("{}", "unused-tool-gc");
    tool_proof.kind = ReadProjectionKind::Tool;
    tool_proof.tool_name = "read_memories".into();
    tool_proof.producer_message_id = Some("tool-producer".into());
    tool_proof.producer_output_envelope_id = Some(tool_proof.source_envelope.envelope_id.clone());
    tool_proof.tool_call_id = Some("tool-call-1".into());
    tool_proof.actor_id = fixture.session.actor_id.clone();
    tool_proof.root_conversation_id = fixture.session.conversation_id.clone();
    tool_proof.source_device_ref = fixture
        .session
        .agent_data
        .as_ref()
        .unwrap()
        .source_device_ref
        .clone();
    let tool_id = tool_proof.usage.projection_id.clone();
    projection::prepare_on(
        &fixture.store.db,
        &tool_proof,
        "{}",
        &AgentDataPolicy::default(),
        tool_proof.created_at_unix_ms + 1,
    )
    .await
    .unwrap();
    let current_row = projection::load_on(&fixture.store.db, "1", &current_id)
        .await
        .unwrap()
        .unwrap()
        .row;
    let tool_row = projection::load_on(&fixture.store.db, "1", &tool_id)
        .await
        .unwrap()
        .unwrap()
        .row;
    let future_now = (current_row.unused_until_ms.max(tool_row.unused_until_ms) + 1) as u64;
    let before = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let outcome =
        super::super::output_archive::gc::collect_actor(&fixture.store.db, future_now, 64)
            .await
            .unwrap();
    assert!(outcome.removed >= 1);
    assert!(
        projection::load_on(&fixture.store.db, "1", &current_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        projection::load_on(&fixture.store.db, "1", &tool_id)
            .await
            .unwrap()
            .is_some(),
        "unconsumed kind='tool' projections must stay preserved for frozen replay"
    );
    let after = quota::Entity::find()
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before.metadata_bytes - after.metadata_bytes,
        outcome.refunded_metadata_bytes
    );
}

#[tokio::test]
async fn snapshot_policy_pushing_proof_over_64kib_drops_trailing_summaries_and_sets_has_more() {
    use crate::entity::agent_memory_revision as fact_revision;
    use desk_agent_protocol::ai_agent::source::HistoryDependency;
    use sea_orm::ActiveModelTrait;

    let fixture = Fixture::new("current-proof-m9-drop").await;
    let m1 = fixture
        .session
        .agent_data
        .as_ref()
        .unwrap()
        .current_memories[0]
        .memory_id
        .clone();
    let (m2, m2_source_id, _) = super::memory_read::seed_at_generation(
        &fixture.store,
        1,
        "m9-second",
        "Prefer Chinese for m9-second",
    )
    .await;
    fact::Entity::update_many()
        .col_expr(fact::Column::LastAccessedAtMs, Expr::value(500_i64))
        .filter(fact::Column::MemoryId.eq(&m1))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    fact::Entity::update_many()
        .col_expr(fact::Column::LastAccessedAtMs, Expr::value(100_i64))
        .col_expr(fact::Column::AcceptedInputSeq, Expr::value(1_i64))
        .filter(fact::Column::MemoryId.eq(&m2))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    let ev = evidence::Entity::find()
        .filter(evidence::Column::MemoryId.eq(&m2))
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    let orig = origin::Entity::find()
        .filter(origin::Column::Id.eq(ev.origin_id))
        .one(&fixture.store.db)
        .await
        .unwrap()
        .unwrap();
    origin::Entity::update_many()
        .col_expr(origin::Column::AcceptedInputSeq, Expr::value(1_i64))
        .filter(origin::Column::Id.eq(orig.id))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    fact_revision::Entity::update_many()
        .col_expr(fact_revision::Column::AcceptedInputSeq, Expr::value(1_i64))
        .filter(fact_revision::Column::MemoryId.eq(&m2))
        .exec(&fixture.store.db)
        .await
        .unwrap();
    super::owner_memory::rebuild_evidence_proof(&fixture.store, &m2_source_id).await;

    let mut policy: SourceUsePolicy = serde_json::from_str(&orig.policy_json).unwrap();
    policy.fixed_destinations = std::iter::once(fixture.destination.clone())
        .chain((0..650).map(|idx| DestinationIdentity::Model {
            connection_id: format!("conn-b-{idx}"),
            connection_revision: 1,
            model_id: format!("model-b-{idx}"),
            profile_revision: 1,
        }))
        .collect();
    let large_origin = origin::ActiveModel {
        actor_id: sea_orm::ActiveValue::Set(orig.actor_id.clone()),
        device_ref: sea_orm::ActiveValue::Set(orig.device_ref.clone()),
        conversation_id: sea_orm::ActiveValue::Set(orig.conversation_id.clone()),
        root_conversation_id: sea_orm::ActiveValue::Set(orig.root_conversation_id.clone()),
        native_id: sea_orm::ActiveValue::Set("m9-large-policy-origin".into()),
        accepted_input_seq: sea_orm::ActiveValue::Set(1),
        kind: sea_orm::ActiveValue::Set(orig.kind.clone()),
        original_sha256: sea_orm::ActiveValue::Set(orig.original_sha256.clone()),
        history_admitted: sea_orm::ActiveValue::Set(orig.history_admitted),
        deletion_generation: sea_orm::ActiveValue::Set(1),
        deleted_at_ms: sea_orm::ActiveValue::Set(None),
        policy_json: sea_orm::ActiveValue::Set(serde_json::to_string(&policy).unwrap()),
        created_at_ms: sea_orm::ActiveValue::Set(orig.created_at_ms),
        statement_timezone: sea_orm::ActiveValue::Set(orig.statement_timezone.clone()),
        ..Default::default()
    }
    .insert(&fixture.store.db)
    .await
    .unwrap();
    let deps = vec![HistoryDependency {
        source_id: desk_diagnose_core::native_ids::fixture_source_id(&"m9-large-policy"),
        source_revision: 1,
        origin_id: large_origin.id,
        origin_deletion_generation: 1,
        policy_revision: policy.policy_revision,
        expires_at_unix_ms: None,
    }];
    fact_revision::Entity::update_many()
        .col_expr(
            fact_revision::Column::DependenciesJson,
            Expr::value(serde_json::to_string(&deps).unwrap()),
        )
        .filter(fact_revision::Column::MemoryId.eq(&m2))
        .exec(&fixture.store.db)
        .await
        .unwrap();

    let prepared = current::prepare(
        &fixture.store.db,
        &fixture.session,
        &fixture.destination,
        "m9-proof-drop",
        12 * 1024,
    )
    .await
    .unwrap();
    assert!(prepared.has_more);
    assert_eq!(prepared.summaries.len(), 1);
    assert_eq!(prepared.summaries[0].memory_id, m1);
    let stored = projection::load_on(&fixture.store.db, "1", &prepared.uses[0].projection_id)
        .await
        .unwrap()
        .unwrap();
    stored.proof.validate_current_proof_budget().unwrap();
}
