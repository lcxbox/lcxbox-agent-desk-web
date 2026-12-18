//! Bounded current-fact selection under original native preparation fences.
//! All original source/session reads precede the final read-proof quota write.

use super::{
    AgentStoreError,
    conversation_search::now_ms,
    memory_view::{self, AuthorizedMemoryView, MemoryReadAuthorization},
    signed, unsigned,
};
use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
use crate::entity::{agent_memory as memory, agent_read_projection as projection};
use desk_agent_protocol::{
    ai_agent::{memory::MemoryUsePurpose, source::SourceReadPurpose},
    data_lineage::DestinationIdentity,
};
use desk_diagnose_core::{
    ai_agent::{
        current_memory::{CurrentMemoryPayload, CurrentMemorySummary},
        data_access::agent_scope,
        memory_access::{MemoryAccessScope, usable_memory_scope},
        read_projection::{CurrentMemoryPreparation, ReadProjectionKind, ReadProjectionProof},
        retrieval_query::QuerySourceVersion,
        seam::{AgentDataReadUse, CurrentMemoryBlock},
    },
    session::{AgentSessionSurface, PersistedAgentSession},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait, sea_query::Condition,
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

pub(super) async fn fact_devices_on<C: ConnectionTrait>(
    db: &C,
    session: &PersistedAgentSession,
    scope: &MemoryAccessScope,
) -> Result<BTreeSet<String>, AgentStoreError> {
    if scope.request_device_refs.is_empty() {
        return Ok(scope.current_device_refs().iter().cloned().collect());
    }
    if !session.has_admitted_personal_input() {
        return Err(AgentStoreError::Inaccessible);
    }
    let ids = desk_agent_data_store::device_roster::current_request_devices(db, session).await?;
    let instance = session
        .agent_data
        .as_ref()
        .and_then(|data| data.source_instance_id.as_deref())
        .ok_or(AgentStoreError::Inaccessible)?;
    let devices = crate::agent_run_event_store::eligible_request_device_ids(db, &ids)
        .await
        .map_err(|_| AgentStoreError::Inaccessible)?;
    Ok(devices
        .iter()
        .map(|id| super::source_device_ref(instance, id))
        .filter(|reference| scope.request_device_refs.contains(reference))
        .collect())
}

pub(crate) async fn prepare(
    db: &DatabaseConnection,
    session: &PersistedAgentSession,
    destination: &DestinationIdentity,
    preparation_id: &str,
    maximum_bytes: usize,
) -> Result<CurrentMemoryBlock, AgentStoreError> {
    if session.surface != AgentSessionSurface::AiAgent
        || !session.uses_owner_agent_data()
        || maximum_bytes == 0
        || !matches!(destination, DestinationIdentity::Model { .. })
        || destination.validate().is_err()
    {
        return Err(AgentStoreError::Inaccessible);
    }
    let data = session
        .agent_data
        .as_ref()
        .ok_or(AgentStoreError::Inaccessible)?;
    ReadProjectionProof::current_logical_id(session, preparation_id)
        .map_err(AgentStoreError::Invalid)?;
    if data.temporary || !desk_diagnose_core::ai_agent::data_access::eligible_origin(session) {
        return Ok(empty(data.memory_state_generation));
    }
    let txn = db.begin().await?;
    match desk_diagnose_core::future::boxed(|| {
        prepare_on(&txn, session, destination, preparation_id, maximum_bytes)
    })
    .await
    {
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

async fn prepare_on(
    db: &DatabaseTransaction,
    session: &PersistedAgentSession,
    destination: &DestinationIdentity,
    preparation_id: &str,
    maximum_bytes: usize,
) -> Result<CurrentMemoryBlock, AgentStoreError> {
    let now = now_ms()?;
    let fence =
        desk_diagnose_core::future::boxed(|| super::current_native::prepare_on(db, session, now))
            .await?;
    if !fence.enabled {
        fence.finish_on(now_ms()?.max(now)).await?;
        return Ok(empty(fence.access.memory_state_generation));
    }
    let scope = usable_memory_scope(session, now).ok_or(AgentStoreError::Inaccessible)?;
    let current_scope = agent_scope(session).map_err(AgentStoreError::Invalid)?;
    let devices = desk_diagnose_core::future::boxed(|| fact_devices_on(db, session, scope))
        .await?
        .into_iter()
        .take(fence.policy.limits.retrieval.episode.query_devices as usize)
        .collect();
    // A withdrawn device changes the allowed fact set even within the same
    // input and memory generation. Keep the original preparation immutable.
    let selected_preparation_id;
    let preparation_id = if scope.request_device_refs.is_empty() {
        preparation_id
    } else {
        use desk_diagnose_core::native_ids::{self, Kind};
        selected_preparation_id = native_ids::stable(
            Kind::AgentReadProjection,
            &("selected-memory-devices", preparation_id, &devices),
        );
        &selected_preparation_id
    };
    ReadProjectionProof::current_logical_id(session, preparation_id)
        .map_err(AgentStoreError::Invalid)?;
    let episode = &session
        .agent_data
        .as_ref()
        .ok_or(AgentStoreError::Inaccessible)?
        .retrieval_budget
        .episode_id;
    let authority = MemoryReadAuthorization {
        actor_id: &session.actor_id,
        current_device_ref: &scope.current_device_ref,
        agent_scope: &current_scope,
        scope,
        access: &fence.access,
        platform: &fence.policy,
        destination,
        requested_devices: &devices,
        observation_generation: fence.access.memory_state_generation,
        now_unix_ms: now,
    };
    let context = CurrentMemoryPreparation {
        session,
        access: &fence.access,
        destination,
        preparation_id,
        maximum_bytes,
        authority_deadline: fence.deadline,
        now,
    };
    let selection =
        desk_diagnose_core::future::boxed(|| select_on(db, &authority, context)).await?;
    if selection.views.is_empty() {
        fence.finish_on(now_ms()?.max(now)).await?;
        return Ok(empty(fence.access.memory_state_generation));
    }
    let mut has_more = selection.has_more;
    let mut views = selection.views;
    let (payload, content, proof) = loop {
        if views.is_empty() {
            fence.finish_on(now_ms()?.max(now)).await?;
            return Ok(empty(fence.access.memory_state_generation));
        }
        let summaries = views.iter().map(summary_item).collect();
        let payload =
            CurrentMemoryPayload::new(fence.access.memory_state_generation, has_more, summaries);
        let Some(content) = payload
            .encode(maximum_bytes, now)
            .map_err(AgentStoreError::Invalid)?
        else {
            views.pop();
            has_more = true;
            continue;
        };
        let selected = views
            .iter()
            .map(|view| view.usage.clone())
            .collect::<Vec<_>>();
        let Ok(mut proof) = ReadProjectionProof::for_current_memories(context, &content, &selected)
        else {
            views.pop();
            has_more = true;
            continue;
        };
        let view = desk_diagnose_core::ai_agent::retained_copy::OwnerHistoryReadValidation::for_prepared_projection(&proof)
            .map_err(AgentStoreError::Invalid)?;
        proof.snapshot_policy = super::owner_copy::inspect_on(db, &view, now)
            .await?
            .map(|copy| copy.policy);
        if proof.validate_current_proof_budget().is_err() {
            views.pop();
            has_more = true;
            continue;
        }
        break (payload, content, proof);
    };
    let existing = projection::Entity::find()
        .filter(projection::Column::ActorId.eq(&session.actor_id))
        .filter(projection::Column::RootConversationId.eq(&session.conversation_id))
        .filter(projection::Column::RetrievalEpisodeId.eq(episode))
        .filter(projection::Column::LogicalCallId.eq(&proof.logical_call_id))
        .one(db)
        .await?;
    if let Some(row) = existing {
        let check_now = now_ms()?.max(now);
        if row.first_consumed_at_ms.is_some()
            || row.revoked_at_ms.is_some()
            || row.unused_until_ms > signed(check_now)?
        {
            let stored = super::projection::decode_row(row)?;
            if stored.row.revoked_at_ms.is_some()
                || stored.proof.kind != ReadProjectionKind::CurrentMemories
            {
                return Err(AgentStoreError::Inaccessible);
            }
            let cached_content = stored
                .row
                .result_json
                .as_deref()
                .ok_or(AgentStoreError::Inaccessible)?;
            let consumed = stored.row.first_consumed_at_ms.map(unsigned).transpose()?;
            stored
                .proof
                .validate_current_replay(context, cached_content, consumed)
                .map_err(AgentStoreError::Invalid)?;
            let cached_payload =
                CurrentMemoryPayload::decode(cached_content, maximum_bytes, check_now)
                    .map_err(AgentStoreError::Invalid)?;
            desk_diagnose_core::future::boxed(|| {
                validate_payload_on(db, &authority, &cached_payload, &stored.proof.usage)
            })
            .await?;
            let deadline = fence.finish_on(now_ms()?.max(now)).await?;
            live(&stored.proof, consumed, deadline, now_ms()?.max(now))?;
            return Ok(block(cached_payload, &stored.proof));
        }
    }
    let fresh_at = now_ms()?.max(now);
    let fresh_authority = MemoryReadAuthorization {
        now_unix_ms: fresh_at,
        ..authority
    };
    desk_diagnose_core::future::boxed(|| {
        validate_payload_on(db, &fresh_authority, &payload, &proof.usage)
    })
    .await?;
    let deadline = fence.finish_on(now_ms()?.max(now)).await?;
    live(&proof, None, deadline, now_ms()?.max(now))?;
    // No original source or native SELECT/UPDATE may follow this quota phase.
    let stored = desk_agent_data_store::projection::prepare_current_memories_on(
        db,
        &proof,
        &content,
        &fence.policy,
        now_ms()?.max(now),
    )
    .await?;
    if !stored.proof.same_logical_input(&proof)
        || stored.row.result_json.as_deref() != Some(content.as_str())
    {
        return Err(AgentStoreError::Inaccessible);
    }
    let stored_consumed = stored.row.first_consumed_at_ms.map(unsigned).transpose()?;
    live(&stored.proof, stored_consumed, deadline, now_ms()?.max(now))?;
    Ok(block(payload, &stored.proof))
}

#[derive(FromQueryResult)]
struct Candidate {
    memory_id: String,
    revision: i64,
    last_accessed_at_ms: i64,
}

struct Selection {
    views: Vec<AuthorizedMemoryView>,
    has_more: bool,
}

fn summary_item(view: &AuthorizedMemoryView) -> CurrentMemorySummary {
    CurrentMemorySummary {
        memory_id: view.record.memory_id.clone(),
        device: view
            .record
            .source_device
            .as_ref()
            .map(|device| device.device_ref.clone()),
        summary: view.record.summary.clone(),
    }
}

async fn select_on(
    db: &DatabaseTransaction,
    context: &MemoryReadAuthorization<'_>,
    preparation: CurrentMemoryPreparation<'_>,
) -> Result<Selection, AgentStoreError> {
    let mut selected: Vec<AuthorizedMemoryView> = Vec::new();
    let mut summaries = Vec::new();
    let mut cursor: Option<(i64, String)> = None;
    let began = Instant::now();
    let mut visited = 0_u64;
    let mut has_more = false;
    let maximum = u64::from(context.platform.max_retrieval_document_visits)
        .min(context.platform.max_memory_records);
    let summary_limit = context.platform.limits.memory.current_summaries as usize;
    let selection_timeout = Duration::from_millis(
        context
            .platform
            .limits
            .retrieval
            .current_memory_selection_ms,
    );
    loop {
        if selected.len() >= summary_limit
            || visited >= maximum
            || began.elapsed() >= selection_timeout
        {
            has_more = true;
            break;
        }
        let limit = u64::from(context.platform.limits.processing.current_memory_page_size)
            .min(maximum - visited);
        let mut query = memory::Entity::find()
            .select_only()
            .columns([
                memory::Column::MemoryId,
                memory::Column::Revision,
                memory::Column::LastAccessedAtMs,
            ])
            .filter(memory::Column::ActorId.eq(context.actor_id))
            .filter(memory::Column::Status.eq("active"))
            .filter(memory::Column::Body.ne(""))
            .filter(memory::Column::DeviceRef.is_in(
                std::iter::once(String::new()).chain(context.requested_devices.iter().cloned()),
            ))
            .filter(memory::Column::StateGeneration.lte(signed(context.observation_generation)?))
            .filter(memory::Column::ValidFromMs.gt(0))
            .filter(memory::Column::ValidFromMs.lte(signed(context.now_unix_ms)?))
            .filter(
                Condition::any()
                    .add(memory::Column::ValidUntilMs.is_null())
                    .add(memory::Column::ValidUntilMs.gt(signed(context.now_unix_ms)?)),
            )
            .order_by_desc(memory::Column::LastAccessedAtMs)
            .order_by_asc(memory::Column::MemoryId)
            .limit(limit);
        if let Some((time, id)) = &cursor {
            query = query.filter(
                Condition::any()
                    .add(memory::Column::LastAccessedAtMs.lt(*time))
                    .add(
                        Condition::all()
                            .add(memory::Column::LastAccessedAtMs.eq(*time))
                            .add(memory::Column::MemoryId.gt(id)),
                    ),
            );
        }
        let rows = query.into_model::<Candidate>().all(db).await?;
        let finished = rows.len() < limit as usize;
        for candidate in rows {
            if began.elapsed() >= selection_timeout || selected.len() >= summary_limit {
                has_more = true;
                break;
            }
            visited += 1;
            cursor = Some((candidate.last_accessed_at_ms, candidate.memory_id.clone()));
            let version = QuerySourceVersion {
                source_id: candidate.memory_id,
                revision: unsigned(candidate.revision)?,
            };
            let result = desk_diagnose_core::future::boxed(|| {
                memory_view::read_on(db, context, &version, MemoryUsePurpose::SummaryIndex)
            })
            .await;
            let view = match result {
                Ok(view) => view,
                Err(AgentStoreError::Backend(error)) => return Err(error.into()),
                Err(_) => {
                    memory_view::validate_context_on(db, context).await?;
                    continue;
                }
            };
            if began.elapsed() >= selection_timeout {
                has_more = true;
                break;
            }
            summaries.push(summary_item(&view));
            let content = CurrentMemoryPayload::new(
                context.access.memory_state_generation,
                false,
                summaries.clone(),
            )
            .encode(preparation.maximum_bytes, context.now_unix_ms)
            .ok()
            .flatten();
            let fits = if let Some(content) = content {
                let mut usages = selected
                    .iter()
                    .map(|view| view.usage.clone())
                    .collect::<Vec<_>>();
                usages.push(view.usage.clone());
                // Optional automatic recall also observes the full metadata
                // bound. An oversized/conflicting dependency union is omitted;
                // it is never truncated or given an incomplete source label.
                ReadProjectionProof::for_current_memories(preparation, &content, &usages)
                    .and_then(|proof| proof.validate_current_proof_budget())
                    .is_ok()
            } else {
                false
            };
            if fits {
                selected.push(*view);
            } else {
                summaries.pop();
                has_more = true;
            }
        }
        if finished || has_more {
            break;
        }
    }
    Ok(Selection {
        views: selected,
        has_more,
    })
}

async fn validate_payload_on(
    db: &DatabaseTransaction,
    context: &MemoryReadAuthorization<'_>,
    payload: &CurrentMemoryPayload,
    usage: &AgentDataReadUse,
) -> Result<(), AgentStoreError> {
    if payload.memories.len() != usage.memories.len() {
        return Err(AgentStoreError::Inaccessible);
    }
    let mut usage_by_id = std::collections::BTreeMap::new();
    for mem_use in &usage.memories {
        if mem_use.purpose != MemoryUsePurpose::SummaryIndex
            || usage_by_id
                .insert(mem_use.memory_id.as_str(), mem_use)
                .is_some()
        {
            return Err(AgentStoreError::Inaccessible);
        }
    }
    for summary in &payload.memories {
        let Some(mem_use) = usage_by_id.remove(summary.memory_id.as_str()) else {
            return Err(AgentStoreError::Inaccessible);
        };
        let version = QuerySourceVersion {
            source_id: mem_use.memory_id.clone(),
            revision: mem_use.revision,
        };
        let current = desk_diagnose_core::future::boxed(|| {
            memory_view::read_on(db, context, &version, MemoryUsePurpose::SummaryIndex)
        })
        .await?;
        if summary_item(&current) != *summary {
            return Err(AgentStoreError::Inaccessible);
        }
    }
    if !usage_by_id.is_empty() {
        return Err(AgentStoreError::Inaccessible);
    }
    let expiry = super::model_sources::validate_memory_devices_on(
        db,
        context.actor_id,
        context.requested_devices,
        usage,
        context.access,
        context.destination,
        context.platform,
        context.now_unix_ms,
    )
    .await?;
    if expiry != usage.expires_at_unix_ms || usage.purpose != SourceReadPurpose::ModelMemory {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(())
}

fn live(
    proof: &ReadProjectionProof,
    consumed: Option<u64>,
    deadline: u64,
    now: u64,
) -> Result<(), AgentStoreError> {
    if now >= deadline || !proof.preparation_available(now, consumed) {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(())
}
fn empty(generation: u64) -> CurrentMemoryBlock {
    CurrentMemoryBlock {
        memory_state_generation: generation,
        has_more: false,
        summaries: Vec::new(),
        source_envelopes: Vec::new(),
        uses: Vec::new(),
    }
}
fn block(payload: CurrentMemoryPayload, proof: &ReadProjectionProof) -> CurrentMemoryBlock {
    CurrentMemoryBlock {
        memory_state_generation: payload.memory_state_generation,
        has_more: payload.has_more,
        summaries: payload.memories,
        source_envelopes: vec![proof.source_envelope.clone()],
        uses: vec![proof.usage.clone()],
    }
}
