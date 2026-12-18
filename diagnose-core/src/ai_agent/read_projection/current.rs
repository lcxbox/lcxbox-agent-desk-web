//! Pure current-memory summary preparation. Native owner/session/task/source gates remain
//! mandatory at storage and at every actual physical model send.

use super::{ReadProjectionKind, ReadProjectionProof, request_sha256};
use crate::ai_agent::{
    current_memory::{
        CurrentMemoryPayload, MAX_CURRENT_MEMORY_PROOF_BYTES, MAX_CURRENT_MEMORY_PROOF_DEPENDENCIES,
    },
    data_access::{AgentDataToolAccess, agent_scope, eligible_origin},
    memory_access::usable_memory_scope,
    seam::AgentDataReadUse,
};
use crate::{
    native_ids::{self, Kind},
    session::PersistedAgentSession,
};
use desk_agent_protocol::{
    ai_agent::{
        memory::MemoryUsePurpose,
        source::{SourceReadPurpose, validate_source_id},
    },
    data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    },
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Host-created context for one read preparation, never a physical send grant.
#[derive(Clone, Copy)]
pub struct CurrentMemoryPreparation<'a> {
    pub session: &'a PersistedAgentSession,
    pub access: &'a AgentDataToolAccess,
    pub destination: &'a DestinationIdentity,
    pub preparation_id: &'a str,
    pub maximum_bytes: usize,
    pub authority_deadline: u64,
    pub now: u64,
}

impl ReadProjectionProof {
    pub fn current_logical_id(
        session: &PersistedAgentSession,
        preparation_id: &str,
    ) -> Result<String, &'static str> {
        validate_source_id(preparation_id)?;
        let data = session
            .agent_data
            .as_ref()
            .ok_or("missing current-memory session")?;
        Ok(native_ids::stable(
            Kind::AgentReadAuthorization,
            &(
                "current-memory-preparation-v1",
                &session.actor_id,
                &session.conversation_id,
                session.input_revision,
                data.current_actor_input_seq,
                &data.retrieval_budget.episode_id,
                preparation_id,
            ),
        ))
    }

    pub fn for_current_memories(
        context: CurrentMemoryPreparation<'_>,
        content: &str,
        selected: &[AgentDataReadUse],
    ) -> Result<Self, &'static str> {
        let CurrentMemoryPreparation {
            session,
            access,
            destination,
            preparation_id,
            maximum_bytes,
            authority_deadline,
            now,
        } = context;
        if !eligible_origin(session)
            || !matches!(destination, DestinationIdentity::Model { .. })
            || authority_deadline <= now
            || destination.validate().is_err()
        {
            return Err("invalid current-memory preparation context");
        }
        validate_source_id(preparation_id)?;
        access.validate()?;
        let data = session
            .agent_data
            .as_ref()
            .ok_or("missing current-memory session")?;
        let scope = usable_memory_scope(session, now)
            .ok_or("original current-memory consent is unavailable")?;
        scope.validate()?;
        if now < scope.accepted_at_unix_ms
            || !access.settings.automatic_memory_enabled
            || data.memory_state_generation != access.memory_state_generation
            || data.control_generation != access.control_generation
        {
            return Err("current-memory preparation changed its original consent or generation");
        }
        let payload = CurrentMemoryPayload::decode(content, maximum_bytes, now)?;
        if payload.memory_state_generation != access.memory_state_generation
            || payload.memories.iter().any(|memory| {
                memory
                    .device
                    .as_ref()
                    .is_some_and(|device| !scope.current_device_refs().contains(device))
            })
        {
            return Err("current-memory payload generation or current device changed");
        }
        let mut usage = AgentDataReadUse {
            projection_id: native_ids::stable(Kind::AgentReadProjection, &"pending-current-id"),
            source_envelope_id: "pending-current-memory-label".into(),
            purpose: SourceReadPurpose::ModelMemory,
            retrieval_episode_id: data.retrieval_budget.episode_id.clone(),
            scope: agent_scope(session)?,
            policy_revision: access.policy_revision,
            control_generation: access.control_generation,
            memory_state_generation: access.memory_state_generation,
            roots: Vec::new(),
            decision_roots: Vec::new(),
            history_dependencies: Vec::new(),
            memories: Vec::new(),
            expires_at_unix_ms: None,
        };
        super::prepare::aggregate(&mut usage, selected, now)?;
        if !usage.decision_roots.is_empty()
            || usage
                .memories
                .iter()
                .any(|memory| memory.purpose != MemoryUsePurpose::SummaryIndex)
        {
            return Err("current-memory payload contains historical or decision-only sources");
        }
        if usage.history_dependencies.len() > MAX_CURRENT_MEMORY_PROOF_DEPENDENCIES {
            return Err("current-memory proof dependency count exceeds budget");
        }
        let mut rev_by_id = BTreeMap::new();
        for memory in &usage.memories {
            if rev_by_id
                .insert(memory.memory_id.as_str(), memory.revision)
                .is_some()
            {
                return Err("duplicate memory in current-memory usage");
            }
        }
        let payload_ids = payload
            .memories
            .iter()
            .map(|memory| memory.memory_id.as_str())
            .collect::<BTreeSet<_>>();
        let usage_ids = rev_by_id.keys().copied().collect::<BTreeSet<_>>();
        if payload_ids != usage_ids || (!payload.memories.is_empty() && usage.roots.is_empty()) {
            return Err("current-memory payload does not match its complete actual source set");
        }
        let catalog_key = payload
            .memories
            .iter()
            .map(|memory| {
                (
                    memory.memory_id.as_str(),
                    rev_by_id[memory.memory_id.as_str()],
                    memory.device.as_deref(),
                    memory.summary.as_str(),
                )
            })
            .collect::<Vec<_>>();
        let derived_preparation_id = native_ids::stable(
            Kind::AgentReadProjection,
            &(
                "current-memory-catalog-v1",
                preparation_id,
                maximum_bytes as u64,
                payload.has_more,
                &catalog_key,
                &usage.history_dependencies,
            ),
        );
        let logical_id = Self::current_logical_id(session, &derived_preparation_id)?;
        let arguments = serde_json::to_string(&(
            "current-memory-request-v2",
            preparation_id,
            &derived_preparation_id,
            maximum_bytes,
        ))
        .map_err(|_| "invalid current-memory request")?;
        let request_hash = request_sha256(
            crate::model_message_labels::sources::CURRENT_MEMORIES,
            &arguments,
        )?;
        let projection_id = native_ids::stable(
            Kind::AgentReadProjection,
            &("current-memory-read-v1", &logical_id, &request_hash),
        );
        usage.projection_id = projection_id.clone();
        let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let envelope_id = native_ids::stable(
            Kind::Lineage,
            &("current-memory-result-v1", &projection_id, &digest, &usage),
        );
        usage.source_envelope_id = envelope_id.clone();
        let source_envelope = DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id,
            content: ContentRef::ImmutableBlob {
                blob_id: format!("current-memory-{projection_id}"),
                sha256: digest.clone(),
                size_bytes: content.len() as u64,
                media_type: "application/json".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "agent-data-source".into(),
                source_tool_name: crate::model_message_labels::sources::CURRENT_MEMORIES.into(),
                source_object_id: Some(projection_id),
                source_envelope_ids: Vec::new(),
            },
            sensitivity: Sensitivity::Sensitive,
            allowed_destinations: vec![destination.clone()],
            retention: RetentionBoundary {
                expires_at_unix_ms: usage.expires_at_unix_ms,
                delete_with_run: false,
            },
        };
        let mut unused_until = authority_deadline.min(
            now.checked_add(data.retrieval_budget.limits.unused_projection_ttl_ms)
                .ok_or("current-memory deadline overflow")?,
        );
        for deadline in [scope.expires_at_unix_ms, usage.expires_at_unix_ms]
            .into_iter()
            .flatten()
        {
            unused_until = unused_until.min(deadline);
        }
        if unused_until <= now {
            return Err("current-memory preparation expired");
        }
        let proof = Self {
            kind: ReadProjectionKind::CurrentMemories,
            actor_id: session.actor_id.clone(),
            root_conversation_id: session.conversation_id.clone(),
            source_device_ref: data.source_device_ref.clone(),
            input_revision: session.input_revision,
            actor_input_seq: data.current_actor_input_seq,
            task_id: data.retrieval_task_id.clone(),
            producer_message_id: None,
            producer_output_envelope_id: None,
            tool_call_id: None,
            tool_name: crate::model_message_labels::sources::CURRENT_MEMORIES.into(),
            logical_call_id: logical_id,
            request_sha256: request_hash,
            source_envelope,
            snapshot_policy: None,
            usage,
            created_at_unix_ms: now,
            unused_until_unix_ms: unused_until,
        };
        let encoded =
            serde_json::to_vec(&proof).map_err(|_| "invalid current-memory proof encoding")?;
        if encoded.len() > MAX_CURRENT_MEMORY_PROOF_BYTES {
            return Err("current-memory proof size exceeds budget");
        }
        Ok(proof)
    }

    pub fn validate_current_replay(
        &self,
        context: CurrentMemoryPreparation<'_>,
        content: &str,
        consumed_at: Option<u64>,
    ) -> Result<(), &'static str> {
        if self.kind != ReadProjectionKind::CurrentMemories
            || !self.preparation_available(context.now, consumed_at)
        {
            return Err("original current-memory preparation is unavailable");
        }
        let candidate =
            Self::for_current_memories(context, content, std::slice::from_ref(&self.usage))?;
        if !self.same_logical_input(&candidate)
            || self.usage != candidate.usage
            || self.source_envelope != candidate.source_envelope
            || self.unused_until_unix_ms > candidate.unused_until_unix_ms
        {
            return Err("original current-memory preparation changed");
        }
        Ok(())
    }
}
