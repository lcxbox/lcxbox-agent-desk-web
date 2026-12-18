//! Atomic model-initiated batch read of active memory bodies under native gates.

use super::{
    AgentStoreError,
    conversation_search::{now_ms, validate_final_time},
    memory_view::{self, AuthorizedMemoryView, MemoryReadAuthorization},
    retrieval_result::{self, RetrievalResultInput},
    unsigned,
};
use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::agent_memory as memory;
use desk_agent_protocol::ai_agent::{
    history::AgentDeviceScope,
    memory::{MemoryReadRequest, MemoryReadResult, MemoryRecord, MemoryUsePurpose},
    source::SourceReadPurpose,
};
use desk_diagnose_core::{
    ai_agent::{
        data_access::agent_scope,
        memory_access::usable_memory_scope,
        retrieval_query::QuerySourceVersion,
        retrieval_response::{ToolReplyBudget, fit_memory_reads},
        seam::{AgentDataCall, AgentDataRead},
    },
    native_ids::{self, Kind},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use std::collections::BTreeSet;

pub(crate) async fn read(
    db: &DatabaseConnection,
    context: AgentDataCall<'_>,
    request: &MemoryReadRequest,
) -> Result<AgentDataRead<MemoryReadResult>, AgentStoreError> {
    let txn = db.begin().await?;
    match desk_diagnose_core::future::boxed(|| read_on(&txn, context, request)).await {
        Ok(result) => {
            txn.commit().await?;
            Ok(result)
        }
        Err(error) => {
            txn.rollback().await?;
            Err(error)
        }
    }
}

async fn read_on(
    db: &DatabaseTransaction,
    context: AgentDataCall<'_>,
    request: &MemoryReadRequest,
) -> Result<AgentDataRead<MemoryReadResult>, AgentStoreError> {
    let now = now_ms()?;
    let context = AgentDataCall {
        now_unix_ms: now,
        ..context
    };
    let fence =
        desk_diagnose_core::future::boxed(|| super::retrieval_native::prepare_on(db, context, now))
            .await?;
    if let Some(result) = desk_diagnose_core::future::boxed(|| {
        retrieval_result::replay_on::<_, MemoryReadResult>(
            db,
            &fence.context,
            &fence.access,
            &fence.policy,
            SourceReadPurpose::ModelMemory,
            now,
        )
    })
    .await?
    {
        let deadline = fence.finish_on(now_ms()?).await?;
        validate_final_time(&result, deadline, now_ms()?)?;
        return Ok(result);
    }

    if request.memory_ids.is_empty()
        || request.memory_ids.len() > fence.policy.limits.memory.read_batch as usize
    {
        return Err(AgentStoreError::Invalid("invalid memory read batch size"));
    }
    let mut unique_ids = Vec::with_capacity(request.memory_ids.len());
    let mut seen = BTreeSet::new();
    for id in &request.memory_ids {
        if !native_ids::is(Kind::Memory, id) {
            return Err(AgentStoreError::Invalid("invalid memory identifier"));
        }
        if seen.insert(id.as_str()) {
            unique_ids.push(id.clone());
        }
    }

    let scope =
        usable_memory_scope(fence.context.session, now).ok_or(AgentStoreError::Inaccessible)?;
    let agent_scope = agent_scope(fence.context.session).map_err(AgentStoreError::Invalid)?;
    let devices = memory_view::retrieval_devices_on(db, &fence, now)
        .await?
        .into_iter()
        .filter(|device| {
            scope.device_rule == AgentDeviceScope::AllMyDevices
                || scope.current_device_refs().contains(device)
        })
        .collect::<BTreeSet<_>>();
    let authority = MemoryReadAuthorization {
        actor_id: &fence.context.session.actor_id,
        current_device_ref: &scope.current_device_ref,
        agent_scope: &agent_scope,
        scope,
        access: &fence.access,
        platform: &fence.policy,
        destination: fence.context.destination,
        requested_devices: &devices,
        observation_generation: fence.access.memory_state_generation,
        now_unix_ms: now,
    };
    memory_view::validate_context_on(db, &authority).await?;

    let mut views: Vec<Box<AuthorizedMemoryView>> = Vec::new();
    let mut missing_ids = Vec::new();
    for id in &unique_ids {
        let row = memory::Entity::find()
            .filter(memory::Column::ActorId.eq(&fence.context.session.actor_id))
            .filter(memory::Column::MemoryId.eq(id))
            .one(db)
            .await?;
        let Some(row) = row.filter(|r| r.revision > 0) else {
            missing_ids.push(id.clone());
            continue;
        };
        let version = QuerySourceVersion {
            source_id: id.clone(),
            revision: unsigned(row.revision)?,
        };
        match desk_diagnose_core::future::boxed(|| {
            memory_view::read_on(db, &authority, &version, MemoryUsePurpose::BodyRead)
        })
        .await
        {
            Ok(view) => views.push(view),
            Err(AgentStoreError::Backend(error)) => return Err(error.into()),
            Err(_) => {
                memory_view::validate_context_on(db, &authority).await?;
                missing_ids.push(id.clone());
            }
        }
    }

    let records: Vec<MemoryRecord> = views.iter().map(|view| view.record.clone()).collect();
    let budget = ToolReplyBudget::new(&context.tool_call.id, context.maximum_response_bytes)
        .map_err(AgentStoreError::Invalid)?;
    let reply = fit_memory_reads(
        records,
        missing_ids,
        fence.access.memory_state_generation,
        unique_ids.len(),
        &budget,
    )
    .map_err(|err| match err {
        "invalid original memory read candidates" => AgentStoreError::Invalid(err),
        _ => AgentStoreError::ReplyBudget(err),
    })?;
    let selected: Vec<_> = views[..reply.selected_count]
        .iter()
        .map(|view| view.usage.clone())
        .collect();
    let prepared_at = now_ms()?;
    let pending = desk_diagnose_core::future::send_phase(|| {
        retrieval_result::prepare_on(
            db,
            &fence.context,
            &fence.access,
            &fence.policy,
            RetrievalResultInput {
                result: reply.result,
                purpose: SourceReadPurpose::ModelMemory,
                selected: &selected,
            },
            prepared_at,
        )
    })
    .await?;
    let deadline = fence.finish_on(now_ms()?).await?;
    let stored_at = now_ms()?;
    let result = desk_diagnose_core::future::send_phase(|| {
        retrieval_result::store_on(pending, &fence.policy, stored_at)
    })
    .await?;
    let returned_ids: Vec<String> = result
        .result
        .memories
        .iter()
        .map(|memory| memory.memory_id.clone())
        .collect();
    desk_agent_data_store::memory_write::touch_last_accessed_on(
        db,
        &fence.context.session.actor_id,
        &returned_ids,
        stored_at,
    )
    .await?;
    validate_final_time(&result, deadline, now_ms()?)?;
    Ok(result)
}
