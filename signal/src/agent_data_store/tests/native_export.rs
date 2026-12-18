use super::super::{
    native_export::{
        consume_projection_on, load_call_set_before_control_on, load_call_set_on,
        load_consumed_metadata_on, load_on, memory_use_bytes, metadata_bytes, record_on,
        source_use_bytes,
    },
    projection::{load_on as load_projection_on, prepare_on},
};
use super::*;
use crate::entity::{
    agent_data_authorization as authorization, agent_memory_use as memory_use,
    agent_read_projection as projection, agent_source_use as source_use,
    model_egress_receipt as native,
};
use desk_agent_data_store::memory_control::{
    ControlPreparation, ForgetGroupRequest, prepare_forget_group_on,
};
use desk_agent_protocol::ai_agent::memory::MemoryForgetTarget;
use desk_agent_protocol::ai_agent::memory::MemoryUsePurpose;
use desk_agent_protocol::ai_agent::source::{HistoryDependency, SourceReadPurpose};
use desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet;
use desk_diagnose_core::{
    ai_agent::{
        data_control::CurrentMemoryUse,
        native_export::{
            AgentDataExportAuthorization, MAX_NATIVE_EXPORT_TTL_MS, NativeAgentModelCall,
        },
        read_projection::ReadProjectionProof,
    },
    native_ids::{self, Kind},
    sink_authorizer::SinkProjectionAudit,
};
use sea_orm::PaginatorTrait;

// Storage tests deliberately omit live source/task authority. Production callers
// must validate those under their original fences before recording a native use.
fn source_proof(key: &str) -> ReadProjectionProof {
    let mut proof = super::projection::proof("{}", key);
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    proof.created_at_unix_ms = now - 1000;
    proof.unused_until_unix_ms = now + 60_000;
    proof.usage.history_dependencies.push(HistoryDependency {
        source_id: native_ids::fixture_source_id(&"source"),
        source_revision: 1,
        origin_id: native_ids::fixture_origin_id(&"origin"),
        origin_deletion_generation: 1,
        policy_revision: 1,
        expires_at_unix_ms: None,
    });
    proof
        .usage
        .roots
        .push(desk_diagnose_core::ai_agent::seam::AgentReadRoot {
            source_id: proof.usage.history_dependencies[0].source_id.clone(),
            source_revision: 1,
        });
    proof.usage.memories.push(CurrentMemoryUse {
        memory_id: native_ids::stable(Kind::Memory, &"memory"),
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    });
    proof
}

fn grant(
    proof: &ReadProjectionProof,
    call: NativeAgentModelCall,
    now: u64,
) -> AgentDataExportAuthorization {
    let purpose = SourceReadPurpose::ModelMemory;
    let value = AgentDataExportAuthorization {
        authorization_id: native_ids::stable(
            Kind::AgentReadAuthorization,
            &(
                "agent-native-export-v1",
                &proof.actor_id,
                &proof.root_conversation_id,
                &call.physical_call_id,
                &proof.usage.projection_id,
                purpose,
            ),
        ),
        actor_id: proof.actor_id.clone(),
        consumer_conversation_id: proof.root_conversation_id.clone(),
        source_device_ref: proof.source_device_ref.clone(),
        session_version: 1,
        lease_token: 1,
        input_revision: proof.input_revision,
        actor_input_seq: proof.actor_input_seq,
        input_recorded_at_unix_ms: proof.created_at_unix_ms,
        statement_timezone: "UTC".into(),
        retrieval_episode_id: proof.usage.retrieval_episode_id.clone(),
        task_id: None,
        scope: proof.usage.scope.clone(),

        policy_revision: 1,
        source_contract_revision:
            desk_diagnose_core::ai_agent::source_registry::SOURCE_CONTRACT_REVISION,
        memory_state_generation: 1,
        control_generation: 1,
        projection_id: proof.usage.projection_id.clone(),
        source_envelope_id: proof.source_envelope.envelope_id.clone(),
        purpose,
        native_call: call,
        authorized_at_unix_ms: now,
        expires_at_unix_ms: now + MAX_NATIVE_EXPORT_TTL_MS,
    };
    value.validate_projection(proof).unwrap();
    value
}

fn batch_audit(proofs: &[ReadProjectionProof]) -> SinkProjectionAudit {
    SinkProjectionAudit {
        destination: proofs[0].source_envelope.allowed_destinations[0].clone(),
        envelope_ids: proofs
            .iter()
            .map(|proof| proof.source_envelope.envelope_id.clone())
            .collect(),
        total_bytes: proofs.len() * 2,
    }
}

async fn seed_native_on(
    db: &crate::config::connection::DatabaseTransaction,
    proof: &ReadProjectionProof,
    physical: &str,
) -> AgentDataExportAuthorization {
    seed_native_batch_on(db, std::slice::from_ref(proof), physical)
        .await
        .remove(0)
}

async fn seed_native_batch_on(
    db: &crate::config::connection::DatabaseTransaction,
    proofs: &[ReadProjectionProof],
    physical: &str,
) -> Vec<AgentDataExportAuthorization> {
    let proof = &proofs[0];
    let sink = batch_audit(proofs);
    let row = crate::model_egress_store::SignalModelEgressStore::record_dispatch_intent_on(
        db,
        physical.into(),
        "export-1".into(),
        1,
        &sink,
        &proofs
            .iter()
            .map(|proof| proof.source_envelope.clone())
            .collect::<Vec<_>>(),
    )
    .await
    .unwrap();
    crate::model_egress_store::SignalModelEgressStore::link_context_dispatch_on(
        db,
        physical,
        &proof.root_conversation_id,
        false,
    )
    .await
    .unwrap();
    crate::model_egress_store::receipt_inputs(&row).unwrap();
    let call = NativeAgentModelCall {
        physical_call_id: physical.into(),
        model_export_authorization_id: "export-1".into(),
        destination: sink.destination,
        authority_expires_at_unix_ms: None,
    };
    proofs
        .iter()
        .map(|proof| {
            grant(
                proof,
                call.clone(),
                row.authorized_at.timestamp_millis() as u64,
            )
        })
        .collect()
}

#[tokio::test]
async fn native_source_set_capacity_failure_rolls_back_receipt_consumption_uses_and_charges() {
    let store = setup().await;
    let mut policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("source-set-capacity");
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before = crate::entity::agent_quota::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let txn = store.db.begin().await.unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-source-set-capacity").await;
    let seal = desk_diagnose_core::ai_agent::native_export::AgentNativeSourceSet::from_grants(
        std::slice::from_ref(&grant),
    )
    .unwrap();
    policy.max_metadata_bytes =
        before.metadata_bytes as u64 + serde_json::to_string(&seal).unwrap().len() as u64 - 1;
    assert!(matches!(
        super::super::native_export::record_call_on(&txn, &[grant], &policy).await,
        Err(AgentStoreError::Capacity)
    ));
    txn.rollback().await.unwrap();
    assert_eq!(native::Entity::find().count(&store.db).await.unwrap(), 0);
    assert_eq!(
        authorization::Entity::find()
            .count(&store.db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        source_use::Entity::find().count(&store.db).await.unwrap(),
        0
    );
    assert_eq!(
        memory_use::Entity::find().count(&store.db).await.unwrap(),
        0
    );
    assert!(
        load_projection_on(&store.db, "1", &proof.usage.projection_id)
            .await
            .unwrap()
            .unwrap()
            .row
            .first_consumed_at_ms
            .is_none()
    );
    assert_eq!(
        crate::entity::agent_quota::Entity::find()
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn native_grant_use_rows_consumption_and_quota_commit_together_and_replay_once() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("one");
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-1").await;
    let accepted = record_on(&txn, &grant, &policy).await.unwrap();
    let charged = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 1);
    let projection = load_projection_on(&txn, "1", &proof.usage.projection_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        projection.row.first_consumed_at_ms,
        Some(grant.authorized_at_unix_ms as i64)
    );
    assert_eq!(
        projection.row.last_consumed_at_ms,
        projection.row.first_consumed_at_ms
    );
    let replay = record_on(&txn, &grant, &policy).await.unwrap();
    assert_eq!(replay.row, accepted.row);
    assert_eq!(
        quota::Entity::find()
            .filter(quota::Column::ActorId.eq("1"))
            .one(&txn)
            .await
            .unwrap()
            .unwrap(),
        charged
    );
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 1);
    txn.commit().await.unwrap();
    assert!(
        load_on(&store.db, "2", &grant.authorization_id)
            .await
            .unwrap()
            .is_none()
    );
    let source = source_use::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    let memory = memory_use::Entity::find()
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(source.expires_at_ms.is_none() && memory.expires_at_ms.is_none());
    let use_bytes = metadata_bytes(&accepted.row).unwrap()
        + source_use_bytes(&source).unwrap()
        + memory_use_bytes(&memory).unwrap();
    assert!(use_bytes > accepted.row.proof_json.len() as i64);
}

#[tokio::test]
async fn capacity_failure_rolls_back_the_original_native_receipt_as_well_as_all_source_uses() {
    let store = setup().await;
    let mut policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("capacity");
    let txn = store.db.begin().await.unwrap();
    let prepared = prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&store.db)
        .await
        .unwrap()
        .unwrap();
    policy.max_metadata_bytes = before.metadata_bytes as u64;
    let txn = store.db.begin().await.unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-capacity").await;
    assert!(matches!(
        record_on(&txn, &grant, &policy).await,
        Err(AgentStoreError::Capacity)
    ));
    txn.rollback().await.unwrap();
    assert_eq!(native::Entity::find().count(&store.db).await.unwrap(), 0);
    assert_eq!(
        authorization::Entity::find()
            .count(&store.db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        source_use::Entity::find().count(&store.db).await.unwrap(),
        0
    );
    assert_eq!(
        memory_use::Entity::find().count(&store.db).await.unwrap(),
        0
    );
    assert_eq!(
        load_projection_on(&store.db, "1", &proof.usage.projection_id)
            .await
            .unwrap()
            .unwrap()
            .row,
        prepared.row
    );
    assert_eq!(
        quota::Entity::find()
            .filter(quota::Column::ActorId.eq("1"))
            .one(&store.db)
            .await
            .unwrap()
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn a_prepared_result_or_mismatched_native_audit_never_counts_as_an_actual_use() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("audit");
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    let accepted = seed_native_on(&txn, &proof, "physical-audit").await;
    for case in 0..4 {
        let mut changed = accepted.clone();
        match case {
            0 => changed.native_call.physical_call_id = "different-call".into(),
            1 => changed.native_call.model_export_authorization_id = "different-export".into(),
            2 => {
                changed.native_call.destination =
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                        connection_id: "another-account".into(),
                        connection_revision: 1,
                        model_id: "model".into(),
                        profile_revision: 1,
                    }
            }
            _ => changed.authorized_at_unix_ms += 1,
        }
        assert!(record_on(&txn, &changed, &policy).await.is_err());
    }
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 0);
    assert!(
        load_projection_on(&txn, "1", &proof.usage.projection_id)
            .await
            .unwrap()
            .unwrap()
            .row
            .first_consumed_at_ms
            .is_none()
    );
    let mut unbound = proof.clone();
    unbound.usage.projection_id = native_ids::stable(Kind::AgentReadProjection, &"not-stored");
    let missing = grant(
        &unbound,
        accepted.native_call,
        accepted.authorized_at_unix_ms,
    );
    assert!(record_on(&txn, &missing, &policy).await.is_err());
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn revoked_preparation_and_missing_reverse_uses_fail_closed_without_new_charges() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("revoked");
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-revoked").await;
    record_on(&txn, &grant, &policy).await.unwrap();
    let before = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    source_use::Entity::delete_many()
        .filter(source_use::Column::ProjectionId.eq(&grant.projection_id))
        .exec(&txn)
        .await
        .unwrap();
    assert!(record_on(&txn, &grant, &policy).await.is_err());
    assert_eq!(
        quota::Entity::find()
            .filter(quota::Column::ActorId.eq("1"))
            .one(&txn)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    projection::Entity::update_many()
        .col_expr(
            projection::Column::RevokedAtMs,
            sea_orm::sea_query::Expr::value(Some(grant.authorized_at_unix_ms as i64)),
        )
        .filter(projection::Column::ProjectionId.eq(&proof.usage.projection_id))
        .exec(&txn)
        .await
        .unwrap();
    assert!(record_on(&txn, &grant, &policy).await.is_err());
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn verify_use_rows_loads_all_entries_beyond_old_49_and_129_caps() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let mut proof = super::projection::proof("{}", "b3-large");
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    proof.created_at_unix_ms = now - 1000;
    proof.unused_until_unix_ms = now + 60_000;
    for idx in 0..132 {
        let source_id = native_ids::fixture_source_id(&format!("b3-src-{idx}"));
        let origin_id = native_ids::fixture_origin_id(&format!("b3-origin-{idx}"));
        proof.usage.history_dependencies.push(HistoryDependency {
            source_id: source_id.clone(),
            source_revision: 1,
            origin_id,
            origin_deletion_generation: 1,
            policy_revision: 1,
            expires_at_unix_ms: None,
        });
        proof
            .usage
            .roots
            .push(desk_diagnose_core::ai_agent::seam::AgentReadRoot {
                source_id,
                source_revision: 1,
            });
    }
    for idx in 0..52 {
        proof.usage.memories.push(CurrentMemoryUse {
            memory_id: native_ids::stable(Kind::Memory, &format!("b3-mem-{idx}")),
            revision: 1,
            purpose: MemoryUsePurpose::SummaryIndex,
        });
    }
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, now).await.unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-b3-large").await;
    record_on(&txn, &grant, &policy).await.unwrap();
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 132);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 52);
    let replay = record_on(&txn, &grant, &policy).await.unwrap();
    assert_eq!(replay.row.authorization_id, grant.authorization_id);
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn shared_projection_reuses_use_rows_across_calls_without_recharging_uses() {
    let store = setup().await;
    let mut policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("reuse");
    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    let after_prep = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();

    let grant1 = seed_native_on(&txn, &proof, "physical-reuse-1").await;
    record_on(&txn, &grant1, &policy).await.unwrap();
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 1);
    let after_first = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    let source = source_use::Entity::find().one(&txn).await.unwrap().unwrap();
    let memory = memory_use::Entity::find().one(&txn).await.unwrap().unwrap();
    let use_bytes = source_use_bytes(&source).unwrap() + memory_use_bytes(&memory).unwrap();
    assert!(use_bytes > 0);
    let call1_delta = after_first.metadata_bytes - after_prep.metadata_bytes;
    let auth_and_set_delta = call1_delta - use_bytes;
    assert!(auth_and_set_delta < call1_delta);

    policy.max_metadata_bytes = (after_first.metadata_bytes + auth_and_set_delta) as u64;
    let grant2 = seed_native_on(&txn, &proof, "physical-reuse-2").await;
    record_on(&txn, &grant2, &policy).await.unwrap();
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 2);
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 1);
    let after_second = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_second.metadata_bytes - after_first.metadata_bytes,
        auth_and_set_delta
    );

    policy.max_metadata_bytes += auth_and_set_delta as u64;
    let grant3 = seed_native_on(&txn, &proof, "physical-reuse-3").await;
    record_on(&txn, &grant3, &policy).await.unwrap();
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 3);
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 1);
    let after_third = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after_third.metadata_bytes - after_second.metadata_bytes,
        auth_and_set_delta
    );

    record_on(&txn, &grant2, &policy).await.unwrap();
    record_on(&txn, &grant3, &policy).await.unwrap();
    assert_eq!(
        quota::Entity::find()
            .filter(quota::Column::ActorId.eq("1"))
            .one(&txn)
            .await
            .unwrap()
            .unwrap(),
        after_third
    );
    for grant in [&grant1, &grant2, &grant3] {
        let set = AgentNativeSourceSet::from_grants(std::slice::from_ref(grant)).unwrap();
        assert_eq!(load_call_set_on(&txn, &set).await.unwrap().len(), 1);
    }
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn snapshot_consumption_before_first_send_still_inserts_and_charges_use_rows() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let proof = source_proof("snapshot-first");
    let txn = store.db.begin().await.unwrap();
    let prepared = prepare_on(&txn, &proof, "{}", &policy, proof.created_at_unix_ms + 1)
        .await
        .unwrap();
    consume_projection_on(&txn, &prepared, proof.created_at_unix_ms + 500)
        .await
        .unwrap();
    let consumed = load_projection_on(&txn, "1", &proof.usage.projection_id)
        .await
        .unwrap()
        .unwrap();
    assert!(consumed.row.first_consumed_at_ms.is_some());
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 0);
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 0);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 0);

    let before = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    let grant = seed_native_on(&txn, &proof, "physical-snapshot-first").await;
    let accepted = record_on(&txn, &grant, &policy).await.unwrap();
    assert_eq!(authorization::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(source_use::Entity::find().count(&txn).await.unwrap(), 1);
    assert_eq!(memory_use::Entity::find().count(&txn).await.unwrap(), 1);

    let set = AgentNativeSourceSet::from_grants(std::slice::from_ref(&grant)).unwrap();
    let set_bytes = serde_json::to_string(&set).unwrap().len() as i64;
    let source = source_use::Entity::find().one(&txn).await.unwrap().unwrap();
    let memory = memory_use::Entity::find().one(&txn).await.unwrap().unwrap();
    let after = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.metadata_bytes - before.metadata_bytes,
        set_bytes
            + metadata_bytes(&accepted.row).unwrap()
            + source_use_bytes(&source).unwrap()
            + memory_use_bytes(&memory).unwrap()
    );
    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn four_state_use_row_verification_and_empty_or_partial_edges() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    store.settings(1, &policy).await.unwrap();
    let txn = store.db.begin().await.unwrap();

    // (a) History-only projection (memories empty, history_dependencies non-empty)
    let mut history_only = source_proof("four-state-history");
    history_only.logical_call_id = "preparation-four-state-h".into();
    history_only.usage.memories.clear();
    prepare_on(
        &txn,
        &history_only,
        "{}",
        &policy,
        history_only.created_at_unix_ms + 1,
    )
    .await
    .unwrap();
    let h_grant1 = seed_native_on(&txn, &history_only, "physical-h-1").await;
    record_on(&txn, &h_grant1, &policy).await.unwrap();
    assert_eq!(
        source_use::Entity::find()
            .filter(source_use::Column::ProjectionId.eq(&history_only.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        memory_use::Entity::find()
            .filter(memory_use::Column::ProjectionId.eq(&history_only.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        0
    );
    let h_after1 = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    let h_grant2 = seed_native_on(&txn, &history_only, "physical-h-2").await;
    let h_accepted2 = record_on(&txn, &h_grant2, &policy).await.unwrap();
    let h_set2 = AgentNativeSourceSet::from_grants(std::slice::from_ref(&h_grant2)).unwrap();
    let h_after2 = quota::Entity::find()
        .filter(quota::Column::ActorId.eq("1"))
        .one(&txn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        h_after2.metadata_bytes - h_after1.metadata_bytes,
        serde_json::to_string(&h_set2).unwrap().len() as i64
            + metadata_bytes(&h_accepted2.row).unwrap()
    );

    // (b) Legitimately empty set (memories, history_dependencies, roots all empty)
    let mut empty = source_proof("four-state-empty");
    empty.logical_call_id = "preparation-four-state-e".into();
    empty.usage.memories.clear();
    empty.usage.history_dependencies.clear();
    empty.usage.roots.clear();
    prepare_on(&txn, &empty, "{}", &policy, empty.created_at_unix_ms + 1)
        .await
        .unwrap();
    let e_grant1 = seed_native_on(&txn, &empty, "physical-e-1").await;
    record_on(&txn, &e_grant1, &policy).await.unwrap();
    let e_grant2 = seed_native_on(&txn, &empty, "physical-e-2").await;
    record_on(&txn, &e_grant2, &policy).await.unwrap();
    assert_eq!(
        source_use::Entity::find()
            .filter(source_use::Column::ProjectionId.eq(&empty.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        memory_use::Entity::find()
            .filter(memory_use::Column::ProjectionId.eq(&empty.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        0
    );

    // (c) Partial missing source_use row or partial missing memory_use row
    let mut partial_src = source_proof("four-state-partial-src");
    partial_src.logical_call_id = "preparation-four-state-ps".into();
    let extra_source_id = native_ids::fixture_source_id(&"extra-source");
    partial_src
        .usage
        .history_dependencies
        .push(HistoryDependency {
            source_id: extra_source_id.clone(),
            source_revision: 1,
            origin_id: native_ids::fixture_origin_id(&"extra-origin"),
            origin_deletion_generation: 1,
            policy_revision: 1,
            expires_at_unix_ms: None,
        });
    partial_src
        .usage
        .roots
        .push(desk_diagnose_core::ai_agent::seam::AgentReadRoot {
            source_id: extra_source_id.clone(),
            source_revision: 1,
        });
    prepare_on(
        &txn,
        &partial_src,
        "{}",
        &policy,
        partial_src.created_at_unix_ms + 1,
    )
    .await
    .unwrap();
    let ps_grant1 = seed_native_on(&txn, &partial_src, "physical-ps-1").await;
    record_on(&txn, &ps_grant1, &policy).await.unwrap();
    assert_eq!(
        source_use::Entity::find()
            .filter(source_use::Column::ProjectionId.eq(&partial_src.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        2
    );
    source_use::Entity::delete_many()
        .filter(source_use::Column::ProjectionId.eq(&partial_src.usage.projection_id))
        .filter(source_use::Column::SourceId.eq(&extra_source_id))
        .exec(&txn)
        .await
        .unwrap();
    let ps_grant2 = seed_native_on(&txn, &partial_src, "physical-ps-2").await;
    assert!(matches!(
        record_on(&txn, &ps_grant2, &policy).await,
        Err(AgentStoreError::Inaccessible)
    ));

    let mut partial_mem = source_proof("four-state-partial-mem");
    partial_mem.logical_call_id = "preparation-four-state-pm".into();
    let extra_mem_id = native_ids::stable(Kind::Memory, &"extra-memory");
    partial_mem.usage.memories.push(CurrentMemoryUse {
        memory_id: extra_mem_id.clone(),
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    });
    prepare_on(
        &txn,
        &partial_mem,
        "{}",
        &policy,
        partial_mem.created_at_unix_ms + 1,
    )
    .await
    .unwrap();
    let pm_grant1 = seed_native_on(&txn, &partial_mem, "physical-pm-1").await;
    record_on(&txn, &pm_grant1, &policy).await.unwrap();
    assert_eq!(
        memory_use::Entity::find()
            .filter(memory_use::Column::ProjectionId.eq(&partial_mem.usage.projection_id))
            .count(&txn)
            .await
            .unwrap(),
        2
    );
    memory_use::Entity::delete_many()
        .filter(memory_use::Column::ProjectionId.eq(&partial_mem.usage.projection_id))
        .filter(memory_use::Column::MemoryId.eq(&extra_mem_id))
        .exec(&txn)
        .await
        .unwrap();
    let pm_grant2 = seed_native_on(&txn, &partial_mem, "physical-pm-2").await;
    assert!(matches!(
        record_on(&txn, &pm_grant2, &policy).await,
        Err(AgentStoreError::Inaccessible)
    ));

    // (d) has_existing_auth == true with all use rows deleted
    let mut all_missing = source_proof("four-state-all-missing");
    all_missing.logical_call_id = "preparation-four-state-am".into();
    prepare_on(
        &txn,
        &all_missing,
        "{}",
        &policy,
        all_missing.created_at_unix_ms + 1,
    )
    .await
    .unwrap();
    let am_grant1 = seed_native_on(&txn, &all_missing, "physical-am-1").await;
    record_on(&txn, &am_grant1, &policy).await.unwrap();
    source_use::Entity::delete_many()
        .filter(source_use::Column::ProjectionId.eq(&all_missing.usage.projection_id))
        .exec(&txn)
        .await
        .unwrap();
    memory_use::Entity::delete_many()
        .filter(memory_use::Column::ProjectionId.eq(&all_missing.usage.projection_id))
        .exec(&txn)
        .await
        .unwrap();
    let am_grant2 = seed_native_on(&txn, &all_missing, "physical-am-2").await;
    assert!(matches!(
        record_on(&txn, &am_grant2, &policy).await,
        Err(AgentStoreError::Inaccessible)
    ));

    txn.rollback().await.unwrap();
}

#[tokio::test]
async fn suppression_revokes_all_projection_authorizations_without_revoking_projection() {
    let store = setup().await;
    let policy = AgentDataPolicy::default();
    let (memory_id, _source_id, origin_id) =
        super::owner_memory::seed(&store, 1, "b1-suppression").await;
    let original_source_id = native_ids::fixture_source_id(&("b1-suppression", "original"));

    let mut proof = super::projection::proof("{}", "b1-shared");
    let now = jiff::Timestamp::now().as_millisecond() as u64;
    proof.created_at_unix_ms = now - 10_000;
    proof.unused_until_unix_ms = now + 60_000;
    proof.usage.history_dependencies.push(HistoryDependency {
        source_id: original_source_id.clone(),
        source_revision: 1,
        origin_id,
        origin_deletion_generation: 1,
        policy_revision: 1,
        expires_at_unix_ms: None,
    });
    proof
        .usage
        .roots
        .push(desk_diagnose_core::ai_agent::seam::AgentReadRoot {
            source_id: original_source_id,
            source_revision: 1,
        });
    proof.usage.memories.push(CurrentMemoryUse {
        memory_id: memory_id.clone(),
        revision: 1,
        purpose: MemoryUsePurpose::SummaryIndex,
    });

    let txn = store.db.begin().await.unwrap();
    prepare_on(&txn, &proof, "{}", &policy, now - 5_000)
        .await
        .unwrap();
    let grant1 = seed_native_on(&txn, &proof, "physical-b1-1").await;
    let grant2 = seed_native_on(&txn, &proof, "physical-b1-2").await;
    record_on(&txn, &grant1, &policy).await.unwrap();
    record_on(&txn, &grant2, &policy).await.unwrap();
    let set1 = AgentNativeSourceSet::from_grants(std::slice::from_ref(&grant1)).unwrap();
    let set2 = AgentNativeSourceSet::from_grants(std::slice::from_ref(&grant2)).unwrap();
    let originals1 = authorization::Entity::find()
        .filter(authorization::Column::PhysicalCallId.eq("physical-b1-1"))
        .all(&txn)
        .await
        .unwrap();
    assert_eq!(originals1.len(), 1);

    let owner_input_seq = desk_agent_data_store::runtime_on(&txn, "1")
        .await
        .unwrap()
        .input_seq as u64;
    let ControlPreparation::Prepared(pending) = prepare_forget_group_on(
        &txn,
        "1",
        &ForgetGroupRequest {
            operation_id: "b1-forget-op".into(),
            producer_message_id: "producer-b1".into(),
            call_message_sha256: "c".repeat(64),
            owner_input_seq,
            targets: vec![MemoryForgetTarget {
                memory_id,
                expected_revision: 1,
            }],
        },
        now + 5_000,
    )
    .await
    .unwrap() else {
        panic!("expected Prepared control");
    };

    let auths = authorization::Entity::find()
        .filter(authorization::Column::ProjectionId.eq(&proof.usage.projection_id))
        .all(&txn)
        .await
        .unwrap();
    assert_eq!(auths.len(), 2);
    assert!(
        auths
            .iter()
            .all(|row| row.revoked_at_ms == Some(pending.revocation_time()))
    );
    let loaded_proj = load_projection_on(&txn, "1", &proof.usage.projection_id)
        .await
        .unwrap()
        .unwrap();
    assert!(loaded_proj.row.revoked_at_ms.is_none());

    assert!(matches!(
        load_call_set_on(&txn, &set1).await,
        Err(AgentStoreError::Inaccessible)
    ));
    assert!(matches!(
        load_call_set_on(&txn, &set2).await,
        Err(AgentStoreError::Inaccessible)
    ));
    let before_control = load_call_set_before_control_on(&txn, &set1, &pending, &originals1)
        .await
        .unwrap();
    assert_eq!(before_control.len(), 1);
    assert_eq!(
        before_control[0].row.authorization_id,
        grant1.authorization_id
    );

    let consumed1 = load_consumed_metadata_on(&txn, &set1).await.unwrap();
    let consumed2 = load_consumed_metadata_on(&txn, &set2).await.unwrap();
    assert_eq!(consumed1.len(), 1);
    assert_eq!(consumed2.len(), 1);
    assert!(consumed1[0].projection_revoked_at_ms.is_none());
    assert!(consumed2[0].projection_revoked_at_ms.is_none());

    txn.rollback().await.unwrap();
}

mod batch;
