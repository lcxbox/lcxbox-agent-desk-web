use super::retrieval_native::Frame;
use super::*;
use crate::entity::{
    agent_control_receipt as control_receipt, agent_data_authorization as authorization,
    agent_memory as fact, agent_origin as origin, agent_read_projection as projection_row,
};
use desk_agent_protocol::ai_agent::{
    memory::{MemoryDeleteRequest, MemoryReadRequest, MemoryUsePurpose},
    source::SourceReadPurpose,
};
use desk_diagnose_core::{
    ai_agent::{
        data_tools,
        history::serialized_tool_response_bytes,
        seam::{MemoryForgetCall, MemoryForgetOutcome},
    },
    chat::ToolCall,
    native_ids::{self, Kind},
    seam::SessionSeam,
    session::AgentSessionSurface,
};
use sea_orm::{PaginatorTrait, sea_query::Expr};

pub(super) async fn seed_at_generation(
    store: &TestStore,
    generation: i64,
    label: &str,
    body: &str,
) -> (String, String, i64) {
    let before = runtime_on(&store.db, "1").await.unwrap();
    let seeded = super::owner_memory::seed_with_body(store, 1, label, body).await;
    fact::Entity::update_many()
        .col_expr(fact::Column::StateGeneration, Expr::value(generation))
        .filter(fact::Column::MemoryId.eq(&seeded.0))
        .exec(&store.db)
        .await
        .unwrap();
    desk_agent_data_store::entity::agent_memory_revision::Entity::update_many()
        .col_expr(
            desk_agent_data_store::entity::agent_memory_revision::Column::StateGeneration,
            Expr::value(generation),
        )
        .filter(
            desk_agent_data_store::entity::agent_memory_revision::Column::MemoryId.eq(&seeded.0),
        )
        .exec(&store.db)
        .await
        .unwrap();
    runtime::Entity::update_many()
        .col_expr(
            runtime::Column::MemoryStateGeneration,
            Expr::value(before.memory_state_generation),
        )
        .col_expr(runtime::Column::Revision, Expr::value(before.revision))
        .filter(runtime::Column::ActorId.eq("1"))
        .exec(&store.db)
        .await
        .unwrap();
    seeded
}

#[tokio::test]
async fn batch_read_memories_dedupes_returns_bodies_updates_last_accessed_and_replays_idempotently()
{
    let frame =
        Frame::with_prepared_calls("memory-read-batch", true, None, async |store, session| {
            let first = session.agent_data.as_ref().unwrap().current_memories[0]
                .memory_id
                .clone();
            let (second, _, _) =
                seed_at_generation(store, 1, "batch-second", "Use Rust tests").await;
            vec![ToolCall {
                id: "memory-read-call".into(),
                name: desk_agent_protocol::tool_names::MEMORY_READ.into(),
                arguments_json: serde_json::json!({"target": "current",
                    "memory_ids": [first, second, first]
                })
                .to_string(),
            }]
        })
        .await;
    let host = crate::agent_session_store::SignalAgentSessionStore::new(frame.store.db.clone())
        .with_client_metadata(None, AgentSessionSurface::AiAgent);
    let port = SessionSeam::memory(&host).unwrap();
    let data_tools::ParsedDataCall::ReadMemories(req) =
        data_tools::parse(frame.context().tool_call).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(req.memory_ids.len(), 2);

    let grants_before = authorization::Entity::find()
        .count(&frame.store.db)
        .await
        .unwrap();
    let first = port.memory_read(frame.context(), &req).await.unwrap();
    assert_eq!(first.result.memories.len(), 2);
    assert_eq!(first.result.memories[0].memory_id, req.memory_ids[0]);
    assert_eq!(first.result.memories[1].memory_id, req.memory_ids[1]);
    assert!(first.result.omitted_ids.is_empty());
    assert!(first.result.missing_ids.is_empty());
    assert_eq!(first.result.memories[1].content, "Use Rust tests");
    assert_eq!(first.result.memories[1].summary, "Summary: batch-second");
    let proof = first.projection.as_ref().unwrap();
    assert_eq!(proof.usage.purpose, SourceReadPurpose::ModelMemory);
    assert_eq!(proof.usage.memories.len(), 2);
    assert!(
        proof
            .usage
            .memories
            .iter()
            .all(|usage| usage.purpose == MemoryUsePurpose::BodyRead)
    );
    let serialized = serde_json::to_string(&first.result).unwrap();
    proof.validate_cached_result(&serialized).unwrap();
    assert_eq!(
        authorization::Entity::find()
            .count(&frame.store.db)
            .await
            .unwrap(),
        grants_before
    );

    let touched_rows = fact::Entity::find()
        .filter(fact::Column::MemoryId.is_in(req.memory_ids.clone()))
        .all(&frame.store.db)
        .await
        .unwrap();
    assert_eq!(touched_rows.len(), 2);
    assert!(touched_rows.iter().all(|row| row.last_accessed_at_ms > 1));

    let charged = quota::Entity::find()
        .one(&frame.store.db)
        .await
        .unwrap()
        .unwrap();
    let replay = port.memory_read(frame.context(), &req).await.unwrap();
    assert_eq!(replay.result, first.result);
    assert_eq!(replay.projection, first.projection);
    assert_eq!(
        quota::Entity::find()
            .one(&frame.store.db)
            .await
            .unwrap()
            .unwrap(),
        charged
    );
    assert_eq!(
        fact::Entity::find()
            .filter(fact::Column::MemoryId.is_in(req.memory_ids.clone()))
            .all(&frame.store.db)
            .await
            .unwrap(),
        touched_rows
    );
}

#[tokio::test]
async fn read_memories_reports_missing_and_omitted_ids_without_touching_omitted_or_forgotten_rows()
{
    let mut forgotten_id = String::new();
    let mut omitted_id = String::new();
    let mut fit_id = String::new();
    let unknown_id = native_ids::stable(Kind::Memory, &("1", "never-created"));

    let frame =
        Frame::with_prepared_calls("memory-read-partial", true, Some(1500), async |store, _| {
            let (fit, _, _) = seed_at_generation(store, 1, "fit-prefix", &"A".repeat(450)).await;
            let (omit, _, _) = seed_at_generation(store, 1, "omit-tail", &"B".repeat(900)).await;
            let (forgotten, _, _) =
                seed_at_generation(store, 1, "gone-item", "Already forgotten").await;
            let before_rt = runtime_on(&store.db, "1").await.unwrap();
            store
                .forget_memory(
                    1,
                    &MemoryDeleteRequest {
                        memory_id: forgotten.clone(),
                        expected_revision: 1,
                        operation_id: "forget-for-read-missing".into(),
                    },
                    &AgentDataPolicy::default(),
                    2_000,
                )
                .await
                .unwrap();
            runtime::Entity::update_many()
                .col_expr(
                    runtime::Column::MemoryStateGeneration,
                    Expr::value(before_rt.memory_state_generation),
                )
                .col_expr(
                    runtime::Column::ControlGeneration,
                    Expr::value(before_rt.control_generation),
                )
                .col_expr(runtime::Column::Revision, Expr::value(before_rt.revision))
                .filter(runtime::Column::ActorId.eq("1"))
                .exec(&store.db)
                .await
                .unwrap();
            fit_id = fit.clone();
            omitted_id = omit.clone();
            forgotten_id = forgotten.clone();
            vec![ToolCall {
                id: "memory-read-partial-call".into(),
                name: desk_agent_protocol::tool_names::MEMORY_READ.into(),
                arguments_json: serde_json::json!({"target": "current",
                    "memory_ids": [fit, omit, forgotten, unknown_id]
                })
                .to_string(),
            }]
        })
        .await;

    let req = MemoryReadRequest {
        memory_ids: vec![
            fit_id.clone(),
            omitted_id.clone(),
            forgotten_id.clone(),
            unknown_id.clone(),
        ],
    };
    let res = super::super::memory_read::read(&frame.store.db, frame.context(), &req)
        .await
        .unwrap();
    assert_eq!(res.result.memories.len(), 1);
    assert_eq!(res.result.memories[0].memory_id, fit_id);
    assert_eq!(res.result.omitted_ids, vec![omitted_id.clone()]);
    assert_eq!(
        res.result.missing_ids,
        vec![forgotten_id.clone(), unknown_id.clone()]
    );
    let encoded = serde_json::to_string(&res.result).unwrap();
    assert!(
        serialized_tool_response_bytes(&frame.context().tool_call.id, &encoded, None).unwrap()
            <= 1500
    );
    let proof = res.projection.as_ref().unwrap();
    assert_eq!(proof.usage.memories.len(), 1);
    assert_eq!(proof.usage.memories[0].memory_id, fit_id);
    assert_eq!(proof.usage.memories[0].purpose, MemoryUsePurpose::BodyRead);

    let fit_row = fact::Entity::find()
        .filter(fact::Column::MemoryId.eq(&fit_id))
        .one(&frame.store.db)
        .await
        .unwrap()
        .unwrap();
    let omit_row = fact::Entity::find()
        .filter(fact::Column::MemoryId.eq(&omitted_id))
        .one(&frame.store.db)
        .await
        .unwrap()
        .unwrap();
    assert!(fit_row.last_accessed_at_ms > 1);
    assert_eq!(omit_row.last_accessed_at_ms, 1);
}

#[tokio::test]
async fn read_memories_rejects_oversized_first_item_with_model_safe_reply_budget() {
    for single in [true, false] {
        let mut huge_id = String::new();
        let mut second_id = String::new();
        let frame = Frame::with_prepared_calls(
            &format!("memory-read-overflow-{single}"),
            true,
            Some(900),
            async |store, _| {
                let (huge, _, _) = seed_at_generation(store, 1, "huge", &"H".repeat(1600)).await;
                let (second, _, _) = seed_at_generation(store, 1, "small", "tiny body").await;
                huge_id = huge.clone();
                second_id = second.clone();
                let ids = if single {
                    vec![huge]
                } else {
                    vec![huge, second]
                };
                vec![ToolCall {
                    id: "memory-read-overflow-call".into(),
                    name: desk_agent_protocol::tool_names::MEMORY_READ.into(),
                    arguments_json: serde_json::json!({"target": "current", "memory_ids": ids })
                        .to_string(),
                }]
            },
        )
        .await;
        let req = MemoryReadRequest {
            memory_ids: if single {
                vec![huge_id.clone()]
            } else {
                vec![huge_id.clone(), second_id]
            },
        };
        let before_projections = projection_row::Entity::find()
            .count(&frame.store.db)
            .await
            .unwrap();
        let before_quota = quota::Entity::find()
            .one(&frame.store.db)
            .await
            .unwrap()
            .unwrap();
        let host = crate::agent_session_store::SignalAgentSessionStore::new(frame.store.db.clone())
            .with_client_metadata(None, AgentSessionSurface::AiAgent);
        let err = SessionSeam::memory(&host)
            .unwrap()
            .memory_read(frame.context(), &req)
            .await
            .err()
            .expect("oversized first item must return model-safe reply budget error");
        assert!(err.safe_for_model);
        assert_eq!(err.kind, desk_agent_protocol::AgentErrorKind::InvalidInput);
        assert_eq!(
            projection_row::Entity::find()
                .count(&frame.store.db)
                .await
                .unwrap(),
            before_projections
        );
        assert_eq!(
            quota::Entity::find()
                .one(&frame.store.db)
                .await
                .unwrap()
                .unwrap(),
            before_quota
        );
        let huge_row = fact::Entity::find()
            .filter(fact::Column::MemoryId.eq(&huge_id))
            .one(&frame.store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(huge_row.last_accessed_at_ms, 1);
    }
}

#[tokio::test]
async fn read_memories_allows_cross_device_owner_memory_excluded_from_summary_index() {
    let mut other_device_memory = String::new();
    let frame =
        Frame::with_prepared_calls("memory-read-cross-device", true, None, async |store, _| {
            let (other_mem, _, origin_id) =
                seed_at_generation(store, 1, "other-owner-dev", "Other device fact").await;
            let original = origin::Entity::find()
                .filter(origin::Column::Id.eq(origin_id))
                .one(&store.db)
                .await
                .unwrap()
                .unwrap();
            fact::Entity::update_many()
                .col_expr(
                    fact::Column::DeviceRef,
                    Expr::value(original.device_ref.clone()),
                )
                .col_expr(
                    fact::Column::ScopeKey,
                    Expr::value(format!("device:{}", original.device_ref)),
                )
                .filter(fact::Column::MemoryId.eq(&other_mem))
                .exec(&store.db)
                .await
                .unwrap();
            other_device_memory = other_mem.clone();
            vec![ToolCall {
                id: "read-other-device-mem".into(),
                name: desk_agent_protocol::tool_names::MEMORY_READ.into(),
                arguments_json: serde_json::json!({"target": "current", "memory_ids": [other_mem] }).to_string(),
            }]
        })
        .await;

    // `SummaryIndex` excludes other-device memories in this single-device session,
    // while `BodyRead` via `read_memories` reads any authorized owner device.
    let current = super::super::current_memory::prepare(
        &frame.store.db,
        &frame.session,
        frame.context().destination,
        "summary-index-filter",
        8192,
    )
    .await
    .unwrap();
    assert!(
        !current
            .summaries
            .iter()
            .any(|summary| summary.memory_id == other_device_memory)
    );

    let req = MemoryReadRequest {
        memory_ids: vec![other_device_memory.clone()],
    };
    let read = super::super::memory_read::read(&frame.store.db, frame.context(), &req)
        .await
        .unwrap();
    assert_eq!(read.result.memories.len(), 1);
    assert_eq!(read.result.memories[0].memory_id, other_device_memory);
    assert_eq!(read.result.memories[0].content, "Other device fact");
}

#[tokio::test]
async fn forget_memories_rejects_summary_only_target_as_unobserved_and_commits_after_body_read() {
    // 1. SummaryIndex only -> MemoryForgetOutcome::UnobservedTarget with zero DB mutations.
    let mut frame = Frame::configured("forget-summary-only", true, |session| {
        let seen = &session.agent_data.as_ref().unwrap().current_memories[0];
        vec![ToolCall {
            id: "forget-summary-only-call".into(),
            name: desk_agent_protocol::tool_names::MEMORY_MANAGE.into(),
            arguments_json: serde_json::json!({
                "operation": "forget",
                "memory_id": seen.memory_id,
                "expected_revision": seen.revision,
            })
            .to_string(),
        }]
    })
    .await;
    let host = crate::agent_session_store::SignalAgentSessionStore::new(frame.store.db.clone())
        .with_client_metadata(None, AgentSessionSurface::AiAgent);
    let port = SessionSeam::memory_mutation(&host).unwrap();
    let targets = data_tools::forget_batch(
        &frame
            .session
            .conversation
            .last()
            .unwrap()
            .tool_calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments_json: c.arguments_json.clone(),
            })
            .collect::<Vec<_>>(),
        &Default::default(),
    )
    .unwrap()
    .unwrap();
    let before_memories = fact::Entity::find().all(&frame.store.db).await.unwrap();
    let before_version = frame.session.version;
    let producer_message_id = frame
        .session
        .conversation
        .last()
        .unwrap()
        .message_id
        .clone();
    let destination = frame.context().destination.clone();
    let now_unix_ms = frame.now;
    let call = MemoryForgetCall {
        operation_id: "forget-summary-only-op",
        producer_message_id: &producer_message_id,
        targets: &targets,
        destination: &destination,
        now_unix_ms,
    };
    let outcome = port.forget_group(&mut frame.session, &call).await.unwrap();
    assert!(
        matches!(outcome, MemoryForgetOutcome::UnobservedTarget { .. }),
        "{outcome:?}"
    );
    assert_eq!(frame.session.version, before_version);
    assert_eq!(
        fact::Entity::find().all(&frame.store.db).await.unwrap(),
        before_memories
    );
    assert_eq!(
        control_receipt::Entity::find()
            .count(&frame.store.db)
            .await
            .unwrap(),
        0
    );

    // 2. After BodyRead via read_memories -> MemoryForgetOutcome::Committed.
    let read_frame = Frame::with_call_scope(
        "forget-after-body-read",
        true,
        None,
        true,
        true,
        None,
        async |_, session| {
            let seen = &session.agent_data.as_ref().unwrap().current_memories[0];
            vec![ToolCall {
                id: "read-before-forget".into(),
                name: desk_agent_protocol::tool_names::MEMORY_READ.into(),
                arguments_json:
                    serde_json::json!({"target": "current", "memory_ids": [seen.memory_id] })
                        .to_string(),
            }]
        },
    )
    .await;
    let data_tools::ParsedDataCall::ReadMemories(read_req) =
        data_tools::parse(read_frame.context().tool_call).unwrap()
    else {
        unreachable!()
    };
    let read =
        super::super::memory_read::read(&read_frame.store.db, read_frame.context(), &read_req)
            .await
            .unwrap();
    let mut forget_frame = read_frame
        .after_search(read, None, |session, _| {
            let seen = &session.agent_data.as_ref().unwrap().current_memories[0];
            vec![ToolCall {
                id: "forget-observed-call".into(),
                name: desk_agent_protocol::tool_names::MEMORY_MANAGE.into(),
                arguments_json: serde_json::json!({
                    "operation": "forget",
                    "memory_id": seen.memory_id,
                    "expected_revision": seen.revision,
                })
                .to_string(),
            }]
        })
        .await;
    let producer = forget_frame.session.conversation.last().unwrap().clone();
    let raw_calls = producer
        .tool_calls
        .iter()
        .map(|call| ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        })
        .collect::<Vec<_>>();
    let targets = data_tools::forget_batch(&raw_calls, &Default::default())
        .unwrap()
        .unwrap();
    let host =
        crate::agent_session_store::SignalAgentSessionStore::new(forget_frame.store.db.clone())
            .with_client_metadata(None, AgentSessionSurface::AiAgent);
    let port = SessionSeam::memory_mutation(&host).unwrap();
    let destination = forget_frame.context().destination.clone();
    let now_unix_ms = forget_frame.now;
    let call = MemoryForgetCall {
        operation_id: "forget-after-read-op",
        producer_message_id: &producer.message_id,
        targets: &targets,
        destination: &destination,
        now_unix_ms,
    };
    let outcome = port
        .forget_group(&mut forget_frame.session, &call)
        .await
        .unwrap();
    match outcome {
        MemoryForgetOutcome::Committed(receipt) => assert_eq!(receipt.affected_count, 1),
        other => panic!("expected Committed, got {other:?}"),
    }
}
