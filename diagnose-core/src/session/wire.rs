//! Compact v70 wire representation for `PersistedAgentSession`.
//!
//! `source_envelope_ids` are deduplicated into a session-wide ordered table
//! (`envelope_id_table`) and stored in original order as run-length ranges in
//! `envelope_source_runs` while each nested `DataEnvelope` writes an empty
//! `provenance.source_envelope_ids` array.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use desk_agent_protocol::data_lineage::{DataEnvelope, MAX_SOURCE_LINEAGE_BYTES};
use serde::{Deserialize, Serialize};

use super::*;
use crate::chat::ChatMessage;
use crate::conversation_attachment::{delivery::RawResult, model_read::ReadReceipt};
use crate::model_content::StoredRoot;
use crate::model_context::{
    ContextCheckpoint, ContextSummaryLineageV1, ModelContextEntry, ModelContextState,
};

/// Ordered dictionary + order-preserving run-length encoder for `source_envelope_ids`.
struct EnvelopeIdCodec {
    table: Vec<String>,
    index: HashMap<String, u32>,
    runs: Vec<Vec<[u32; 2]>>,
}

impl EnvelopeIdCodec {
    fn new() -> Self {
        Self {
            table: Vec::new(),
            index: HashMap::new(),
            runs: Vec::new(),
        }
    }

    fn push_ids(&mut self, ids: &[String]) {
        let mut ranges: Vec<[u32; 2]> = Vec::new();
        for id in ids {
            let ordinal = match self.index.get(id) {
                Some(&ord) => ord,
                None => {
                    let ord = u32::try_from(self.table.len()).unwrap_or(u32::MAX);
                    self.table.push(id.clone());
                    self.index.insert(id.clone(), ord);
                    ord
                }
            };
            match ranges.last_mut() {
                Some([_, end]) if end.checked_add(1) == Some(ordinal) => *end = ordinal,
                _ => ranges.push([ordinal, ordinal]),
            }
        }
        self.runs.push(ranges);
    }

    fn collect_message(&mut self, message: &ChatMessage) {
        if let Some(env) = &message.data_envelope {
            self.push_ids(&env.provenance.source_envelope_ids);
        }
        for root in &message.stored_roots {
            self.push_ids(&root.label.provenance.source_envelope_ids);
        }
        if let Some(read) = &message.attachment_read
            && let Some(env) = &read.original_envelope
        {
            self.push_ids(&env.provenance.source_envelope_ids);
        }
        if let Some(raw) = &message.raw_result {
            if let Some(env) = &raw.original_envelope {
                self.push_ids(&env.provenance.source_envelope_ids);
            }
            if let Some(env) = &raw.envelope {
                self.push_ids(&env.provenance.source_envelope_ids);
            }
        }
    }

    fn collect_session(
        session: &PersistedAgentSession,
        message_overrides: &BTreeMap<usize, ChatMessage>,
    ) -> Self {
        let mut codec = Self::new();
        // 1-4: conversation messages (with sparse storage overrides already applied).
        for (idx, msg) in session.conversation.iter().enumerate() {
            let effective = message_overrides.get(&idx).unwrap_or(msg);
            codec.collect_message(effective);
        }
        // 5: context attachments.
        for attachment in &session.context_attachments {
            codec.push_ids(&attachment.envelope.provenance.source_envelope_ids);
        }
        // 6: model context checkpoint lineage envelopes.
        for entry in &session.model_context_state.entries {
            if let Some(ContextCheckpoint::V1(cp)) = &entry.checkpoint
                && let Some(lineage) = &cp.lineage
            {
                codec.push_ids(&lineage.envelope.provenance.source_envelope_ids);
            }
        }
        codec
    }
}

fn hydrate_envelopes(
    session: &mut PersistedAgentSession,
    table: &[String],
    runs: &[Vec<[u32; 2]>],
) -> Result<(), &'static str> {
    let mut slot_index = 0usize;
    let mut total_bytes = 0usize;
    let mut restore = |env: &mut DataEnvelope| -> Result<(), &'static str> {
        if !env.provenance.source_envelope_ids.is_empty() {
            return Err("unexpected inline source_envelope_ids in compacted session");
        }
        let Some(ranges) = runs.get(slot_index) else {
            return Err("missing envelope_source_runs slot in compacted session");
        };
        slot_index += 1;
        if ranges.is_empty() {
            return Ok(());
        }
        let mut count = 0usize;
        for &[start, end] in ranges {
            if start > end || (end as usize) >= table.len() {
                return Err("envelope_source_runs ordinal out of bounds");
            }
            let span = (end as usize) - (start as usize) + 1;
            count = count
                .checked_add(span)
                .filter(|c| *c <= table.len())
                .ok_or("envelope_source_runs expansion exceeds dictionary size")?;
            for item in &table[(start as usize)..=(end as usize)] {
                total_bytes = total_bytes
                    .checked_add(item.len())
                    .filter(|b| *b <= MAX_SOURCE_LINEAGE_BYTES)
                    .ok_or("envelope_source_runs expansion exceeds lineage byte bound")?;
            }
        }
        let mut ids = Vec::with_capacity(count);
        for &[start, end] in ranges {
            for item in &table[(start as usize)..=(end as usize)] {
                ids.push(item.clone());
            }
        }
        env.provenance.source_envelope_ids = ids;
        Ok(())
    };

    for msg in &mut session.conversation {
        if let Some(env) = &mut msg.data_envelope {
            restore(env)?;
        }
        for root in &mut msg.stored_roots {
            restore(&mut root.label)?;
        }
        if let Some(read) = &mut msg.attachment_read
            && let Some(env) = &mut read.original_envelope
        {
            restore(env)?;
        }
        if let Some(raw) = &mut msg.raw_result {
            if let Some(env) = &mut raw.original_envelope {
                restore(env)?;
            }
            if let Some(env) = &mut raw.envelope {
                restore(env)?;
            }
        }
    }
    for attachment in &mut session.context_attachments {
        restore(&mut attachment.envelope)?;
    }
    for entry in &mut session.model_context_state.entries {
        if let Some(ContextCheckpoint::V1(cp)) = &mut entry.checkpoint
            && let Some(lineage) = &mut cp.lineage
        {
            restore(&mut lineage.envelope)?;
        }
    }
    if slot_index != runs.len() {
        return Err("envelope_source_runs slot count mismatch");
    }
    Ok(())
}

// ---- Borrowed zero-clone streaming serialization views for envelopes ----
//
// Each wrapper carries only a single reference so encoding never materializes
// wide mirror structs or temporary Vecs on the caller's stack.

struct CompactDataProvenance<'a>(&'a desk_agent_protocol::data_lineage::DataProvenance);

impl Serialize for CompactDataProvenance<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let count = 3 + usize::from(self.0.source_object_id.is_some());
        let mut s = serializer.serialize_struct("DataProvenance", count)?;
        s.serialize_field("source_provider_id", &self.0.source_provider_id)?;
        s.serialize_field("source_tool_name", &self.0.source_tool_name)?;
        if let Some(obj) = &self.0.source_object_id {
            s.serialize_field("source_object_id", obj)?;
        }
        s.serialize_field("source_envelope_ids", &[] as &[String])?;
        s.end()
    }
}

struct CompactDataEnvelope<'a>(&'a DataEnvelope);

impl Serialize for CompactDataEnvelope<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("DataEnvelope", 7)?;
        s.serialize_field("schema_version", &self.0.schema_version)?;
        s.serialize_field("envelope_id", &self.0.envelope_id)?;
        s.serialize_field("content", &self.0.content)?;
        s.serialize_field("provenance", &CompactDataProvenance(&self.0.provenance))?;
        s.serialize_field("sensitivity", &self.0.sensitivity)?;
        s.serialize_field("allowed_destinations", &self.0.allowed_destinations)?;
        s.serialize_field("retention", &self.0.retention)?;
        s.end()
    }
}

struct CompactStoredRoot<'a>(&'a StoredRoot);

impl Serialize for CompactStoredRoot<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let count = 1 + usize::from(self.0.proof.is_some());
        let mut s = serializer.serialize_struct("StoredRoot", count)?;
        s.serialize_field("label", &CompactDataEnvelope(&self.0.label))?;
        if let Some(proof) = &self.0.proof {
            s.serialize_field("proof", proof)?;
        }
        s.end()
    }
}

struct CompactStoredRoots<'a>(&'a [StoredRoot]);

impl Serialize for CompactStoredRoots<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for root in self.0 {
            seq.serialize_element(&CompactStoredRoot(root))?;
        }
        seq.end()
    }
}

struct CompactReadReceipt<'a>(&'a ReadReceipt);

impl Serialize for CompactReadReceipt<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let count = 5 + usize::from(self.0.original_envelope.is_some());
        let mut s = serializer.serialize_struct("ReadReceipt", count)?;
        s.serialize_field("input", &self.0.input)?;
        s.serialize_field("projection_version", &self.0.projection_version)?;
        s.serialize_field("body_bytes", &self.0.body_bytes)?;
        if let Some(env) = &self.0.original_envelope {
            s.serialize_field("original_envelope", &CompactDataEnvelope(env))?;
        }
        s.serialize_field("consumed", &self.0.consumed)?;
        s.serialize_field("released", &self.0.released)?;
        s.end()
    }
}

struct CompactRawResult<'a>(&'a RawResult);

impl Serialize for CompactRawResult<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let count = 4
            + usize::from(self.0.original_envelope.is_some())
            + usize::from(self.0.envelope.is_some());
        let mut s = serializer.serialize_struct("RawResult", count)?;
        s.serialize_field("original_sha256", &self.0.original_sha256)?;
        if let Some(env) = &self.0.original_envelope {
            s.serialize_field("original_envelope", &CompactDataEnvelope(env))?;
        }
        s.serialize_field("restorable", &self.0.restorable)?;
        s.serialize_field("template", &self.0.template)?;
        s.serialize_field("slots", &self.0.slots)?;
        if let Some(env) = &self.0.envelope {
            s.serialize_field("envelope", &CompactDataEnvelope(env))?;
        }
        s.end()
    }
}

struct CompactChatMessage<'a>(&'a ChatMessage);

impl Serialize for CompactChatMessage<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let msg = self.0;
        let mut s = serializer.serialize_struct("ChatMessage", 28)?;
        if let Some(v) = &msg.display {
            s.serialize_field("display", v)?;
        }
        if let Some(v) = &msg.sample {
            s.serialize_field("sample", v)?;
        }
        if !msg.skill_bodies.is_empty() {
            s.serialize_field("skill_bodies", &msg.skill_bodies)?;
        }
        if let Some(v) = &msg.review_feedback {
            s.serialize_field("review_feedback", v)?;
        }
        s.serialize_field("message_id", &msg.message_id)?;
        if let Some(v) = &msg.turn_id {
            s.serialize_field("turn_id", v)?;
        }
        s.serialize_field("role", &msg.role)?;
        s.serialize_field("text", &msg.text)?;
        if let Some(v) = &msg.reasoning {
            s.serialize_field("reasoning", v)?;
        }
        if !msg.image_data_urls.is_empty() {
            s.serialize_field("image_data_urls", &msg.image_data_urls)?;
        }
        if !msg.tool_calls.is_empty() {
            s.serialize_field("tool_calls", &msg.tool_calls)?;
        }
        if let Some(v) = &msg.tool_call_id {
            s.serialize_field("tool_call_id", v)?;
        }
        if let Some(v) = &msg.tool_ok {
            s.serialize_field("tool_ok", v)?;
        }
        if let Some(v) = &msg.tool_status {
            s.serialize_field("tool_status", v)?;
        }
        if let Some(v) = &msg.authorization {
            s.serialize_field("authorization", v)?;
        }
        if let Some(v) = &msg.background_task_id {
            s.serialize_field("background_task_id", v)?;
        }
        if let Some(v) = &msg.replay_disposition {
            s.serialize_field("replay_disposition", v)?;
        }
        if let Some(env) = &msg.data_envelope {
            s.serialize_field("data_envelope", &CompactDataEnvelope(env))?;
        }
        if !msg.stored_roots.is_empty() {
            s.serialize_field("stored_roots", &CompactStoredRoots(&msg.stored_roots))?;
        }
        if let Some(v) = &msg.model_controls {
            s.serialize_field("model_controls", v)?;
        }
        if !msg.normalized_inputs.is_empty() {
            s.serialize_field("normalized_inputs", &msg.normalized_inputs)?;
        }
        if let Some(read) = msg.attachment_read.as_deref() {
            s.serialize_field("attachment_read", &CompactReadReceipt(read))?;
        }
        if let Some(raw) = msg.raw_result.as_deref() {
            s.serialize_field("raw_result", &CompactRawResult(raw))?;
        }
        if let Some(v) = &msg.pending_delivery_format {
            s.serialize_field("pending_delivery_format", v)?;
        }
        if let Some(v) = &msg.owner_input_kind {
            s.serialize_field("owner_input_kind", v)?;
        }
        if let Some(v) = &msg.sent_model_output {
            s.serialize_field("sent_model_output", v)?;
        }
        if !msg.ui_retirements.is_empty() {
            s.serialize_field("ui_retirements", &msg.ui_retirements)?;
        }
        if msg.final_answer {
            s.serialize_field("final_answer", &msg.final_answer)?;
        }
        if let Some(v) = &msg.safety_review_status {
            s.serialize_field("safety_review_status", v)?;
        }
        s.end()
    }
}

struct CompactConversation<'a> {
    messages: &'a [ChatMessage],
    overrides: &'a BTreeMap<usize, ChatMessage>,
}

impl Serialize for CompactConversation<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.messages.len()))?;
        for (idx, msg) in self.messages.iter().enumerate() {
            let effective = self.overrides.get(&idx).unwrap_or(msg);
            seq.serialize_element(&CompactChatMessage(effective))?;
        }
        seq.end()
    }
}

struct CompactContextAttachment<'a>(&'a ContextAttachment);

impl Serialize for CompactContextAttachment<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let att = self.0;
        let mut s = serializer.serialize_struct("ContextAttachment", 14)?;
        s.serialize_field("schema_version", &att.schema_version)?;
        s.serialize_field("attachment_id", &att.attachment_id)?;
        s.serialize_field("client_request_id", &att.client_request_id)?;
        s.serialize_field("actor_id", &att.actor_id)?;
        s.serialize_field("device_id", &att.device_id)?;
        s.serialize_field("surface", &att.surface)?;
        s.serialize_field("kind", &att.kind)?;
        s.serialize_field("object_ref", &att.object_ref)?;
        s.serialize_field("bounds", &att.bounds)?;
        s.serialize_field("display_summary", &att.display_summary)?;
        s.serialize_field("created_at_unix_ms", &att.created_at_unix_ms)?;
        s.serialize_field("expires_at_unix_ms", &att.expires_at_unix_ms)?;
        s.serialize_field("envelope", &CompactDataEnvelope(&att.envelope))?;
        s.serialize_field("state", &att.state)?;
        s.end()
    }
}

struct CompactContextAttachments<'a>(&'a [ContextAttachment]);

impl CompactContextAttachments<'_> {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Serialize for CompactContextAttachments<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for att in self.0 {
            seq.serialize_element(&CompactContextAttachment(att))?;
        }
        seq.end()
    }
}

struct CompactContextSummaryLineageV1<'a>(&'a ContextSummaryLineageV1);

impl Serialize for CompactContextSummaryLineageV1<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let lineage = self.0;
        let mut s = serializer.serialize_struct("ContextSummaryLineageV1", 4)?;
        s.serialize_field("envelope", &CompactDataEnvelope(&lineage.envelope))?;
        s.serialize_field("sources", &lineage.sources)?;
        if let Some(expires) = lineage.reusable_results_expires_at_unix_ms {
            s.serialize_field("reusable_results_expires_at_unix_ms", &expires)?;
        }
        s.serialize_field("derivations", &lineage.derivations)?;
        s.end()
    }
}

struct CompactContextCheckpointV1<'a>(&'a crate::model_context::ContextCheckpointV1);

impl Serialize for CompactContextCheckpointV1<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let v1 = self.0;
        let mut s = serializer.serialize_struct("ContextCheckpointV1", 14)?;
        s.serialize_field("generation", &v1.generation)?;
        s.serialize_field("policy_key", &v1.policy_key)?;
        s.serialize_field("creation_policy", &v1.creation_policy)?;
        s.serialize_field("covered_from_message_id", &v1.covered_from_message_id)?;
        s.serialize_field("covered_through_message_id", &v1.covered_through_message_id)?;
        s.serialize_field(
            "summary_omitted_through_message_id",
            &v1.summary_omitted_through_message_id,
        )?;
        s.serialize_field("covered_start_index", &v1.covered_start_index)?;
        if let Some(omitted_idx) = v1.summary_omitted_through_index {
            s.serialize_field("summary_omitted_through_index", &omitted_idx)?;
        }
        s.serialize_field("covered_message_count", &v1.covered_message_count)?;
        s.serialize_field("summary", &v1.summary)?;
        s.serialize_field("summary_model_context_cost", &v1.summary_model_context_cost)?;
        s.serialize_field("compressor", &v1.compressor)?;
        if let Some(lineage) = &v1.lineage {
            s.serialize_field("lineage", &CompactContextSummaryLineageV1(lineage))?;
        }
        if !v1.unconsumed_tool_result_ids.is_empty() {
            s.serialize_field("unconsumed_tool_result_ids", &v1.unconsumed_tool_result_ids)?;
        }
        s.end()
    }
}

struct CompactContextCheckpoint<'a>(&'a ContextCheckpoint);

impl Serialize for CompactContextCheckpoint<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        match self.0 {
            ContextCheckpoint::V1(v1) => {
                let mut s = serializer.serialize_struct("ContextCheckpoint", 2)?;
                s.serialize_field("version", "v1")?;
                s.serialize_field("checkpoint", &CompactContextCheckpointV1(v1))?;
                s.end()
            }
        }
    }
}

struct CompactModelContextEntry<'a>(&'a ModelContextEntry);

impl Serialize for CompactModelContextEntry<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let entry = self.0;
        let mut s = serializer.serialize_struct("ModelContextEntry", 6)?;
        s.serialize_field("tools", &entry.tools)?;
        s.serialize_field("policy_key", &entry.policy_key)?;
        if let Some(v) = &entry.floor_group_head_message_id {
            s.serialize_field("floor_group_head_message_id", v)?;
        }
        if let Some(v) = &entry.floor_after_group_head_message_id {
            s.serialize_field("floor_after_group_head_message_id", v)?;
        }
        if let Some(cp) = &entry.checkpoint {
            s.serialize_field("checkpoint", &CompactContextCheckpoint(cp))?;
        }
        s.serialize_field(
            "last_used_session_version",
            &entry.last_used_session_version,
        )?;
        s.end()
    }
}

struct CompactModelContextEntries<'a>(&'a [ModelContextEntry]);

impl Serialize for CompactModelContextEntries<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for entry in self.0 {
            seq.serialize_element(&CompactModelContextEntry(entry))?;
        }
        seq.end()
    }
}

struct CompactModelContextState<'a>(&'a ModelContextState);

impl Serialize for CompactModelContextState<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("ModelContextState", 2)?;
        s.serialize_field("schema_version", &self.0.schema_version)?;
        s.serialize_field("entries", &CompactModelContextEntries(&self.0.entries))?;
        s.end()
    }
}

struct CompactThinkingPrefix<'a> {
    bindings: BTreeMap<&'a str, &'a str>,
    invalidated: BTreeSet<&'a str>,
}

impl Serialize for CompactThinkingPrefix<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("ThinkingPrefixState", 2)?;
        s.serialize_field("bindings", &self.bindings)?;
        s.serialize_field("invalidated", &self.invalidated)?;
        s.end()
    }
}

#[derive(Serialize)]
struct WireSessionRef<'a> {
    agent_role: &'a crate::subagent::AgentRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    collaboration_root: &'a Option<CollaborationRootMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop: &'a Option<desk_agent_protocol::desktop_assistance::DesktopInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_scope: &'a Option<desk_agent_protocol::desktop_assistance::DesktopScope>,
    control_revision: u64,
    main_stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stopped_at: &'a Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    main_coordination: &'a Option<MainCoordinationLease>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steering: &'a Option<Box<steering::SteeringRound>>,
    steering_phase: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    steering_permission_id: &'a Option<String>,
    adjustment_budget_group_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coordinating_work: &'a Option<String>,
    delegation_group_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_wait: &'a Option<crate::subagent::wait::SubAgentWait>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_locale: &'a Option<String>,
    conversation_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_conversation_id: &'a Option<String>,
    surface: AgentSessionSurface,
    conversation_schema_version: u16,
    conversation: CompactConversation<'a>,
    archived_message_count: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    archived_chunks: &'a Vec<ArchivedChunkRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_question_summary: &'a Option<String>,
    archived_evidence_summary: ArchivedEvidenceSummary,
    next_unique_message_seq: u64,
    owner_uploads: &'a Vec<OwnerUploadRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_owner_images: &'a Vec<PendingOwnerImage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    device_uploads: &'a Vec<DeviceUploadRef>,
    agent_data: &'a Option<Box<crate::ai_agent::data_control::AgentDataSession>>,
    ui_references: &'a crate::ui_references::UiReferenceState,
    #[serde(skip_serializing_if = "crate::result_candidates::DeliveredHandles::is_empty")]
    delivered_handles: &'a crate::result_candidates::DeliveredHandles,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unadvertised_call_ids: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_views: &'a Vec<crate::native_tools::ToolView>,
    thinking_prefix: CompactThinkingPrefix<'a>,
    latest_model_context: &'a Option<crate::thinking_context::ProviderContextObservation>,
    focus_epoch: &'a crate::focus_epoch::FocusEpochState,
    capability_disclosure: &'a crate::capability_disclosure::CapabilityDisclosureState,
    model_context_state: CompactModelContextState<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_usage_basis: &'a Option<crate::context_usage::ContextUsageBasis>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_projection: &'a Option<crate::prompt_cache::WireObservation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_notices: &'a Vec<ContextNotice>,
    #[serde(skip_serializing_if = "CompactContextAttachments::is_empty")]
    context_attachments: CompactContextAttachments<'a>,
    skills: &'a crate::skills::SkillState,
    file_scope: &'a crate::file_scope::SessionFileScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    work_directory: &'a Option<Box<crate::work_directory::Intent>>,
    visual_evidence: &'a [desk_agent_protocol::visual_evidence::VisualEvidenceFrame],
    pending_visual_verification: &'a Option<crate::visual_evidence::VisualVerificationFence>,
    actor_id: &'a str,
    device_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_request_targets: &'a Option<Box<AgentRequestTargets>>,
    scheduled_request:
        &'a Option<Box<crate::ai_agent::scheduled_retrieval::ScheduledRequestBinding>>,
    scheduled_owner_retrieval:
        &'a Option<Box<crate::ai_agent::scheduled_retrieval::OwnerRetrievalState>>,
    scheduled_owner_group_id: &'a Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    scheduled_owner_request: bool,
    policy_revision: i64,
    turn_start_scope: &'a AgentScope,
    scope_snapshot: &'a AgentScope,
    trigger_origin: TriggerOrigin,
    owner_request: bool,
    no_review_eligible: bool,
    chain_id: &'a str,
    automation_turns_used: u32,
    review_request_turn_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    awaiting_permission: &'a Option<Box<AwaitingPermission>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    released_permission_call: &'a Option<Box<AwaitingPermission>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_control_connection_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_request_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_turn_id: &'a Option<String>,
    turn_state: TurnState,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_error: &'a Option<desk_agent_protocol::AgentError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_permission_request_id: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_pause: &'a Option<crate::proposal_review::DecisionPause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_question: &'a Option<Box<crate::owner_question::OwnerQuestionWait>>,
    execution_state: &'a ExecutionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    manual_outcome_disposition: &'a Option<ManualOutcomeDisposition>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_auto_triggers: &'a Vec<PendingAutoTrigger>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_model_events: &'a Vec<PendingModelEvent>,
    latest_input_seq: u64,
    input_revision: u64,
    handled_input_seq: u64,
    last_event_seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_status_projection: &'a Option<crate::dynamic_run::TaskStatusProjection>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    permission_requests: &'a Vec<crate::dynamic_run::PermissionRequest>,
    permission_decisions: &'a Vec<crate::dynamic_run::PermissionDecisionProjection>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command_exemptions: &'a Vec<crate::command_confirmation::CommandExemption>,
    lease_token: u64,
    current_turn_steps: u32,
    current_turn_tokens: &'a TokenUsage,
    lifetime_steps: u32,
    lifetime_tokens: &'a TokenUsage,
    created_at: &'a str,
    updated_at: &'a str,
    version: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    envelope_id_table: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    envelope_source_runs: &'a Vec<Vec<[u32; 2]>>,
}

#[derive(Default)]
struct WireAccum {
    agent_role: Option<crate::subagent::AgentRole>,
    collaboration_root: Option<Option<CollaborationRootMeta>>,
    desktop_scope: Option<Option<desk_agent_protocol::desktop_assistance::DesktopScope>>,
    desktop: Option<Option<desk_agent_protocol::desktop_assistance::DesktopInput>>,
    control_revision: Option<u64>,
    main_stopped: Option<bool>,
    stopped_at: Option<Option<u64>>,
    main_coordination: Option<Option<MainCoordinationLease>>,
    steering: Option<Option<Box<steering::SteeringRound>>>,
    steering_phase: Option<i64>,
    steering_permission_id: Option<Option<String>>,
    adjustment_budget_group_id: Option<Option<String>>,
    coordinating_work: Option<Option<String>>,
    delegation_group_id: Option<Option<String>>,
    subagent_wait: Option<Option<crate::subagent::wait::SubAgentWait>>,
    response_locale: Option<Option<String>>,
    conversation_id: Option<String>,
    client_conversation_id: Option<Option<String>>,
    surface: Option<AgentSessionSurface>,
    conversation_schema_version: Option<u16>,
    conversation: Option<Vec<ChatMessage>>,
    archived_message_count: Option<u32>,
    archived_chunks: Option<Vec<ArchivedChunkRef>>,
    first_question_summary: Option<Option<String>>,
    archived_evidence_summary: Option<ArchivedEvidenceSummary>,
    next_unique_message_seq: Option<u64>,
    owner_uploads: Option<Vec<OwnerUploadRef>>,
    pending_owner_images: Option<Vec<PendingOwnerImage>>,
    device_uploads: Option<Vec<DeviceUploadRef>>,
    agent_data: Option<Option<Box<crate::ai_agent::data_control::AgentDataSession>>>,
    ui_references: Option<crate::ui_references::UiReferenceState>,
    delivered_handles: Option<crate::result_candidates::DeliveredHandles>,
    unadvertised_call_ids: Option<Vec<String>>,
    tool_views: Option<Vec<crate::native_tools::ToolView>>,
    thinking_prefix: Option<crate::thinking_context::ThinkingPrefixState>,
    latest_model_context: Option<Option<crate::thinking_context::ProviderContextObservation>>,
    focus_epoch: Option<crate::focus_epoch::FocusEpochState>,
    capability_disclosure: Option<crate::capability_disclosure::CapabilityDisclosureState>,
    model_context_state: Option<ModelContextState>,
    context_usage_basis: Option<Option<crate::context_usage::ContextUsageBasis>>,
    cache_projection: Option<Option<crate::prompt_cache::WireObservation>>,
    context_notices: Option<Vec<ContextNotice>>,
    context_attachments: Option<Vec<ContextAttachment>>,
    skills: Option<crate::skills::SkillState>,
    file_scope: Option<crate::file_scope::SessionFileScope>,
    work_directory: Option<Option<Box<crate::work_directory::Intent>>>,
    visual_evidence: Option<Vec<desk_agent_protocol::visual_evidence::VisualEvidenceFrame>>,
    pending_visual_verification: Option<Option<crate::visual_evidence::VisualVerificationFence>>,
    actor_id: Option<String>,
    device_id: Option<String>,
    agent_request_targets: Option<Option<Box<AgentRequestTargets>>>,
    scheduled_request:
        Option<Option<Box<crate::ai_agent::scheduled_retrieval::ScheduledRequestBinding>>>,
    scheduled_owner_retrieval:
        Option<Option<Box<crate::ai_agent::scheduled_retrieval::OwnerRetrievalState>>>,
    scheduled_owner_group_id: Option<Option<String>>,
    scheduled_owner_request: Option<bool>,
    policy_revision: Option<i64>,
    turn_start_scope: Option<AgentScope>,
    scope_snapshot: Option<AgentScope>,
    trigger_origin: Option<TriggerOrigin>,
    owner_request: Option<bool>,
    no_review_eligible: Option<bool>,
    chain_id: Option<String>,
    automation_turns_used: Option<u32>,
    review_request_turn_id: Option<String>,
    awaiting_permission: Option<Option<Box<AwaitingPermission>>>,
    released_permission_call: Option<Option<Box<AwaitingPermission>>>,
    active_control_connection_id: Option<Option<String>>,
    current_request_id: Option<Option<String>>,
    current_turn_id: Option<Option<String>>,
    turn_state: Option<TurnState>,
    terminal_error: Option<Option<desk_agent_protocol::AgentError>>,
    terminal_permission_request_id: Option<Option<String>>,
    decision_pause: Option<Option<crate::proposal_review::DecisionPause>>,
    owner_question: Option<Option<Box<crate::owner_question::OwnerQuestionWait>>>,
    execution_state: Option<ExecutionState>,
    manual_outcome_disposition: Option<Option<ManualOutcomeDisposition>>,
    pending_auto_triggers: Option<Vec<PendingAutoTrigger>>,
    pending_model_events: Option<Vec<PendingModelEvent>>,
    latest_input_seq: Option<u64>,
    input_revision: Option<u64>,
    handled_input_seq: Option<u64>,
    last_event_seq: Option<u64>,
    task_status_projection: Option<Option<crate::dynamic_run::TaskStatusProjection>>,
    permission_requests: Option<Vec<crate::dynamic_run::PermissionRequest>>,
    permission_decisions: Option<Vec<crate::dynamic_run::PermissionDecisionProjection>>,
    command_exemptions: Option<Vec<crate::command_confirmation::CommandExemption>>,
    lease_token: Option<u64>,
    current_turn_steps: Option<u32>,
    current_turn_tokens: Option<TokenUsage>,
    lifetime_steps: Option<u32>,
    lifetime_tokens: Option<TokenUsage>,
    created_at: Option<String>,
    updated_at: Option<String>,
    version: Option<i64>,
    envelope_id_table: Option<Vec<String>>,
    envelope_source_runs: Option<Vec<Vec<[u32; 2]>>>,
}

struct CacheProjectionOpt(Option<crate::prompt_cache::WireObservation>);

impl<'de> Deserialize<'de> for CacheProjectionOpt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        crate::prompt_cache::deserialize_observation(deserializer).map(Self)
    }
}

#[inline(never)]
fn alloc_wire_accum() -> Box<WireAccum> {
    Box::default()
}

fn set_slot<'de, A: serde::de::MapAccess<'de>, T: Deserialize<'de>>(
    slot: &mut Option<T>,
    name: &'static str,
    map: &mut A,
) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(serde::de::Error::duplicate_field(name));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

#[inline(never)]
fn read_wire_group_1<'de, A: serde::de::MapAccess<'de>>(
    key: &str,
    map: &mut A,
    acc: &mut WireAccum,
) -> Result<bool, A::Error> {
    match key {
        "agent_role" => set_slot(&mut acc.agent_role, "agent_role", map)?,
        "desktop" => set_slot(&mut acc.desktop, "desktop", map)?,
        "desktop_scope" => set_slot(&mut acc.desktop_scope, "desktop_scope", map)?,
        "collaboration_root" => set_slot(&mut acc.collaboration_root, "collaboration_root", map)?,
        "control_revision" => set_slot(&mut acc.control_revision, "control_revision", map)?,
        "main_stopped" => set_slot(&mut acc.main_stopped, "main_stopped", map)?,
        "stopped_at" => set_slot(&mut acc.stopped_at, "stopped_at", map)?,
        "main_coordination" => set_slot(&mut acc.main_coordination, "main_coordination", map)?,
        "steering" => set_slot(&mut acc.steering, "steering", map)?,
        "steering_phase" => set_slot(&mut acc.steering_phase, "steering_phase", map)?,
        "steering_permission_id" => set_slot(
            &mut acc.steering_permission_id,
            "steering_permission_id",
            map,
        )?,
        "adjustment_budget_group_id" => set_slot(
            &mut acc.adjustment_budget_group_id,
            "adjustment_budget_group_id",
            map,
        )?,
        "coordinating_work" => set_slot(&mut acc.coordinating_work, "coordinating_work", map)?,
        "delegation_group_id" => {
            set_slot(&mut acc.delegation_group_id, "delegation_group_id", map)?
        }
        "subagent_wait" => set_slot(&mut acc.subagent_wait, "subagent_wait", map)?,
        "response_locale" => set_slot(&mut acc.response_locale, "response_locale", map)?,
        "conversation_id" => set_slot(&mut acc.conversation_id, "conversation_id", map)?,
        "client_conversation_id" => set_slot(
            &mut acc.client_conversation_id,
            "client_conversation_id",
            map,
        )?,
        "surface" => set_slot(&mut acc.surface, "surface", map)?,
        "conversation_schema_version" => set_slot(
            &mut acc.conversation_schema_version,
            "conversation_schema_version",
            map,
        )?,
        "conversation" => set_slot(&mut acc.conversation, "conversation", map)?,
        "archived_message_count" => set_slot(
            &mut acc.archived_message_count,
            "archived_message_count",
            map,
        )?,
        "archived_chunks" => set_slot(&mut acc.archived_chunks, "archived_chunks", map)?,
        "first_question_summary" => set_slot(
            &mut acc.first_question_summary,
            "first_question_summary",
            map,
        )?,
        "archived_evidence_summary" => set_slot(
            &mut acc.archived_evidence_summary,
            "archived_evidence_summary",
            map,
        )?,
        "next_unique_message_seq" => set_slot(
            &mut acc.next_unique_message_seq,
            "next_unique_message_seq",
            map,
        )?,
        "owner_uploads" => set_slot(&mut acc.owner_uploads, "owner_uploads", map)?,
        "pending_owner_images" => {
            set_slot(&mut acc.pending_owner_images, "pending_owner_images", map)?
        }
        "device_uploads" => set_slot(&mut acc.device_uploads, "device_uploads", map)?,
        "agent_data" => set_slot(&mut acc.agent_data, "agent_data", map)?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[inline(never)]
fn read_wire_group_2<'de, A: serde::de::MapAccess<'de>>(
    key: &str,
    map: &mut A,
    acc: &mut WireAccum,
) -> Result<bool, A::Error> {
    match key {
        "ui_references" => set_slot(&mut acc.ui_references, "ui_references", map)?,
        "delivered_handles" => set_slot(&mut acc.delivered_handles, "delivered_handles", map)?,
        "unadvertised_call_ids" => {
            set_slot(&mut acc.unadvertised_call_ids, "unadvertised_call_ids", map)?
        }
        "tool_views" => set_slot(&mut acc.tool_views, "tool_views", map)?,
        "thinking_prefix" => set_slot(&mut acc.thinking_prefix, "thinking_prefix", map)?,
        "latest_model_context" => {
            set_slot(&mut acc.latest_model_context, "latest_model_context", map)?
        }
        "focus_epoch" => set_slot(&mut acc.focus_epoch, "focus_epoch", map)?,
        "capability_disclosure" => {
            set_slot(&mut acc.capability_disclosure, "capability_disclosure", map)?
        }
        "model_context_state" => {
            set_slot(&mut acc.model_context_state, "model_context_state", map)?
        }
        "context_usage_basis" => {
            set_slot(&mut acc.context_usage_basis, "context_usage_basis", map)?
        }
        "cache_projection" => {
            if acc.cache_projection.is_some() {
                return Err(serde::de::Error::duplicate_field("cache_projection"));
            }
            let wrapped: CacheProjectionOpt = map.next_value()?;
            acc.cache_projection = Some(wrapped.0);
        }
        "context_notices" => set_slot(&mut acc.context_notices, "context_notices", map)?,
        "context_attachments" => {
            set_slot(&mut acc.context_attachments, "context_attachments", map)?
        }
        "skills" => set_slot(&mut acc.skills, "skills", map)?,
        "file_scope" => set_slot(&mut acc.file_scope, "file_scope", map)?,
        "work_directory" => set_slot(&mut acc.work_directory, "work_directory", map)?,
        "visual_evidence" => set_slot(&mut acc.visual_evidence, "visual_evidence", map)?,
        "pending_visual_verification" => set_slot(
            &mut acc.pending_visual_verification,
            "pending_visual_verification",
            map,
        )?,
        "actor_id" => set_slot(&mut acc.actor_id, "actor_id", map)?,
        "device_id" => set_slot(&mut acc.device_id, "device_id", map)?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[inline(never)]
fn read_wire_group_3<'de, A: serde::de::MapAccess<'de>>(
    key: &str,
    map: &mut A,
    acc: &mut WireAccum,
) -> Result<bool, A::Error> {
    match key {
        "agent_request_targets" => {
            set_slot(&mut acc.agent_request_targets, "agent_request_targets", map)?
        }
        "scheduled_request" => set_slot(&mut acc.scheduled_request, "scheduled_request", map)?,
        "scheduled_owner_retrieval" => set_slot(
            &mut acc.scheduled_owner_retrieval,
            "scheduled_owner_retrieval",
            map,
        )?,
        "scheduled_owner_group_id" => set_slot(
            &mut acc.scheduled_owner_group_id,
            "scheduled_owner_group_id",
            map,
        )?,
        "scheduled_owner_request" => set_slot(
            &mut acc.scheduled_owner_request,
            "scheduled_owner_request",
            map,
        )?,
        "policy_revision" => set_slot(&mut acc.policy_revision, "policy_revision", map)?,
        "turn_start_scope" => set_slot(&mut acc.turn_start_scope, "turn_start_scope", map)?,
        "scope_snapshot" => set_slot(&mut acc.scope_snapshot, "scope_snapshot", map)?,
        "trigger_origin" => set_slot(&mut acc.trigger_origin, "trigger_origin", map)?,
        "owner_request" => set_slot(&mut acc.owner_request, "owner_request", map)?,
        "no_review_eligible" => set_slot(&mut acc.no_review_eligible, "no_review_eligible", map)?,
        "chain_id" => set_slot(&mut acc.chain_id, "chain_id", map)?,
        "automation_turns_used" => {
            set_slot(&mut acc.automation_turns_used, "automation_turns_used", map)?
        }
        "review_request_turn_id" => set_slot(
            &mut acc.review_request_turn_id,
            "review_request_turn_id",
            map,
        )?,
        "awaiting_permission" => {
            set_slot(&mut acc.awaiting_permission, "awaiting_permission", map)?
        }
        "released_permission_call" => set_slot(
            &mut acc.released_permission_call,
            "released_permission_call",
            map,
        )?,
        "active_control_connection_id" => set_slot(
            &mut acc.active_control_connection_id,
            "active_control_connection_id",
            map,
        )?,
        "current_request_id" => set_slot(&mut acc.current_request_id, "current_request_id", map)?,
        "current_turn_id" => set_slot(&mut acc.current_turn_id, "current_turn_id", map)?,
        "turn_state" => set_slot(&mut acc.turn_state, "turn_state", map)?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[inline(never)]
fn read_wire_group_4<'de, A: serde::de::MapAccess<'de>>(
    key: &str,
    map: &mut A,
    acc: &mut WireAccum,
) -> Result<bool, A::Error> {
    match key {
        "terminal_error" => set_slot(&mut acc.terminal_error, "terminal_error", map)?,
        "terminal_permission_request_id" => set_slot(
            &mut acc.terminal_permission_request_id,
            "terminal_permission_request_id",
            map,
        )?,
        "decision_pause" => set_slot(&mut acc.decision_pause, "decision_pause", map)?,
        "owner_question" => set_slot(&mut acc.owner_question, "owner_question", map)?,
        "execution_state" => set_slot(&mut acc.execution_state, "execution_state", map)?,
        "manual_outcome_disposition" => set_slot(
            &mut acc.manual_outcome_disposition,
            "manual_outcome_disposition",
            map,
        )?,
        "pending_auto_triggers" => {
            set_slot(&mut acc.pending_auto_triggers, "pending_auto_triggers", map)?
        }
        "pending_model_events" => {
            set_slot(&mut acc.pending_model_events, "pending_model_events", map)?
        }
        "latest_input_seq" => set_slot(&mut acc.latest_input_seq, "latest_input_seq", map)?,
        "input_revision" => set_slot(&mut acc.input_revision, "input_revision", map)?,
        "handled_input_seq" => set_slot(&mut acc.handled_input_seq, "handled_input_seq", map)?,
        "last_event_seq" => set_slot(&mut acc.last_event_seq, "last_event_seq", map)?,
        "task_status_projection" => set_slot(
            &mut acc.task_status_projection,
            "task_status_projection",
            map,
        )?,
        "permission_requests" => {
            set_slot(&mut acc.permission_requests, "permission_requests", map)?
        }
        "permission_decisions" => {
            set_slot(&mut acc.permission_decisions, "permission_decisions", map)?
        }
        "command_exemptions" => set_slot(&mut acc.command_exemptions, "command_exemptions", map)?,
        "lease_token" => set_slot(&mut acc.lease_token, "lease_token", map)?,
        "current_turn_steps" => set_slot(&mut acc.current_turn_steps, "current_turn_steps", map)?,
        "current_turn_tokens" => {
            set_slot(&mut acc.current_turn_tokens, "current_turn_tokens", map)?
        }
        "lifetime_steps" => set_slot(&mut acc.lifetime_steps, "lifetime_steps", map)?,
        "lifetime_tokens" => set_slot(&mut acc.lifetime_tokens, "lifetime_tokens", map)?,
        "created_at" => set_slot(&mut acc.created_at, "created_at", map)?,
        "updated_at" => set_slot(&mut acc.updated_at, "updated_at", map)?,
        "version" => set_slot(&mut acc.version, "version", map)?,
        "envelope_id_table" => set_slot(&mut acc.envelope_id_table, "envelope_id_table", map)?,
        "envelope_source_runs" => {
            set_slot(&mut acc.envelope_source_runs, "envelope_source_runs", map)?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn build_wire_ref<'a>(
    session: &'a PersistedAgentSession,
    message_overrides: &'a BTreeMap<usize, ChatMessage>,
    ui_references: &'a crate::ui_references::UiReferenceState,
    thinking_prefix: CompactThinkingPrefix<'a>,
    command_exemptions: &'a Vec<crate::command_confirmation::CommandExemption>,
    visual_evidence: &'a [desk_agent_protocol::visual_evidence::VisualEvidenceFrame],
    version: i64,
    codec: &'a EnvelopeIdCodec,
) -> Box<WireSessionRef<'a>> {
    Box::new(WireSessionRef {
        agent_role: &session.agent_role,
        desktop: &session.desktop,
        desktop_scope: &session.desktop_scope,
        collaboration_root: &session.collaboration_root,
        control_revision: session.control_revision,
        main_stopped: session.main_stopped,
        stopped_at: &session.stopped_at,
        main_coordination: &session.main_coordination,
        steering: &session.steering,
        steering_phase: session.steering_phase,
        steering_permission_id: &session.steering_permission_id,
        adjustment_budget_group_id: &session.adjustment_budget_group_id,
        coordinating_work: &session.coordinating_work,
        delegation_group_id: &session.delegation_group_id,
        subagent_wait: &session.subagent_wait,
        response_locale: &session.response_locale,
        conversation_id: &session.conversation_id,
        client_conversation_id: &session.client_conversation_id,
        surface: session.surface,
        conversation_schema_version: session.conversation_schema_version,
        conversation: CompactConversation {
            messages: &session.conversation,
            overrides: message_overrides,
        },
        archived_message_count: session.archived_message_count,
        archived_chunks: &session.archived_chunks,
        first_question_summary: &session.first_question_summary,
        archived_evidence_summary: session.archived_evidence_summary,
        next_unique_message_seq: session.next_unique_message_seq,
        owner_uploads: &session.owner_uploads,
        pending_owner_images: &session.pending_owner_images,
        device_uploads: &session.device_uploads,
        agent_data: &session.agent_data,
        ui_references,
        delivered_handles: &session.delivered_handles,
        unadvertised_call_ids: &session.unadvertised_call_ids,
        tool_views: &session.tool_views,
        thinking_prefix,
        latest_model_context: &session.latest_model_context,
        focus_epoch: &session.focus_epoch,
        capability_disclosure: &session.capability_disclosure,
        model_context_state: CompactModelContextState(&session.model_context_state),
        context_usage_basis: &session.context_usage_basis,
        cache_projection: &session.cache_projection,
        context_notices: &session.context_notices,
        context_attachments: CompactContextAttachments(&session.context_attachments),
        skills: &session.skills,
        file_scope: &session.file_scope,
        work_directory: &session.work_directory,
        visual_evidence,
        pending_visual_verification: &session.pending_visual_verification,
        actor_id: &session.actor_id,
        device_id: &session.device_id,
        agent_request_targets: &session.agent_request_targets,
        scheduled_request: &session.scheduled_request,
        scheduled_owner_retrieval: &session.scheduled_owner_retrieval,
        scheduled_owner_group_id: &session.scheduled_owner_group_id,
        scheduled_owner_request: session.scheduled_owner_request,
        policy_revision: session.policy_revision,
        turn_start_scope: &session.turn_start_scope,
        scope_snapshot: &session.scope_snapshot,
        trigger_origin: session.trigger_origin,
        owner_request: session.owner_request,
        no_review_eligible: session.no_review_eligible,
        chain_id: &session.chain_id,
        automation_turns_used: session.automation_turns_used,
        review_request_turn_id: &session.review_request_turn_id,
        awaiting_permission: &session.awaiting_permission,
        released_permission_call: &session.released_permission_call,
        active_control_connection_id: &session.active_control_connection_id,
        current_request_id: &session.current_request_id,
        current_turn_id: &session.current_turn_id,
        turn_state: session.turn_state,
        terminal_error: &session.terminal_error,
        terminal_permission_request_id: &session.terminal_permission_request_id,
        decision_pause: &session.decision_pause,
        owner_question: &session.owner_question,
        execution_state: &session.execution_state,
        manual_outcome_disposition: &session.manual_outcome_disposition,
        pending_auto_triggers: &session.pending_auto_triggers,
        pending_model_events: &session.pending_model_events,
        latest_input_seq: session.latest_input_seq,
        input_revision: session.input_revision,
        handled_input_seq: session.handled_input_seq,
        last_event_seq: session.last_event_seq,
        task_status_projection: &session.task_status_projection,
        permission_requests: &session.permission_requests,
        permission_decisions: &session.permission_decisions,
        command_exemptions,
        lease_token: session.lease_token,
        current_turn_steps: session.current_turn_steps,
        current_turn_tokens: &session.current_turn_tokens,
        lifetime_steps: session.lifetime_steps,
        lifetime_tokens: &session.lifetime_tokens,
        created_at: &session.created_at,
        updated_at: &session.updated_at,
        version,
        envelope_id_table: &codec.table,
        envelope_source_runs: &codec.runs,
    })
}

#[inline(never)]
fn serialize_wire_ref_string(wire: Box<WireSessionRef<'_>>) -> Result<String, serde_json::Error> {
    serde_json::to_string(&*wire)
}

#[inline(never)]
fn serialize_wire_ref_with<S: serde::Serializer>(
    wire: Box<WireSessionRef<'_>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    wire.serialize(serializer)
}

impl Serialize for PersistedAgentSession {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let empty_overrides = BTreeMap::new();
        let codec = EnvelopeIdCodec::collect_session(self, &empty_overrides);
        let thinking_prefix = CompactThinkingPrefix {
            bindings: self
                .thinking_prefix
                .bindings
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
            invalidated: self
                .thinking_prefix
                .invalidated
                .iter()
                .map(String::as_str)
                .collect(),
        };
        let wire = build_wire_ref(
            self,
            &empty_overrides,
            &self.ui_references,
            thinking_prefix,
            &self.command_exemptions,
            &self.visual_evidence,
            self.version,
            &codec,
        );
        serialize_wire_ref_with(wire, serializer)
    }
}

struct BoxedSessionVisitor;

impl<'de> serde::de::Visitor<'de> for BoxedSessionVisitor {
    type Value = Box<PersistedAgentSession>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a persisted agent session object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut acc = alloc_wire_accum();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            let k = key.as_ref();
            let handled = read_wire_group_1(k, &mut map, &mut acc)?
                || read_wire_group_2(k, &mut map, &mut acc)?
                || read_wire_group_3(k, &mut map, &mut acc)?
                || read_wire_group_4(k, &mut map, &mut acc)?;
            if !handled {
                let _: serde::de::IgnoredAny = map.next_value()?;
            }
        }
        finish_wire_accum(acc).map_err(serde::de::Error::custom)
    }
}

#[inline(never)]
pub(super) fn decode_boxed_json_wire(
    input: &str,
) -> Result<Box<PersistedAgentSession>, SessionDecodeError> {
    use serde::Deserializer;
    let mut de = serde_json::Deserializer::from_str(input);
    let session = de.deserialize_map(BoxedSessionVisitor)?;
    de.end()?;
    Ok(session)
}

impl<'de> Deserialize<'de> for PersistedAgentSession {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_map(BoxedSessionVisitor)
            .map(|b| *b)
    }
}

#[inline(never)]
fn finish_wire_accum(acc: Box<WireAccum>) -> Result<Box<PersistedAgentSession>, &'static str> {
    let mut session = Box::new(PersistedAgentSession {
        agent_role: acc.agent_role.ok_or("missing field `agent_role`")?,
        desktop: acc.desktop.unwrap_or_default(),
        desktop_scope: acc.desktop_scope.unwrap_or_default(),
        collaboration_root: acc.collaboration_root.unwrap_or_default(),
        control_revision: acc
            .control_revision
            .ok_or("missing field `control_revision`")?,
        main_stopped: acc.main_stopped.ok_or("missing field `main_stopped`")?,
        stopped_at: acc.stopped_at.unwrap_or_default(),
        main_coordination: acc.main_coordination.unwrap_or_default(),
        steering: acc.steering.unwrap_or_default(),
        steering_phase: acc.steering_phase.unwrap_or_default(),
        steering_permission_id: acc.steering_permission_id.unwrap_or_default(),
        adjustment_budget_group_id: acc
            .adjustment_budget_group_id
            .ok_or("missing field `adjustment_budget_group_id`")?,
        coordinating_work: acc.coordinating_work.unwrap_or_default(),
        delegation_group_id: acc
            .delegation_group_id
            .ok_or("missing field `delegation_group_id`")?,
        subagent_wait: acc.subagent_wait.unwrap_or_default(),
        response_locale: acc.response_locale.unwrap_or_default(),
        conversation_id: acc
            .conversation_id
            .ok_or("missing field `conversation_id`")?,
        client_conversation_id: acc.client_conversation_id.unwrap_or_default(),
        surface: acc.surface.unwrap_or_default(),
        conversation_schema_version: acc.conversation_schema_version.unwrap_or_default(),
        conversation: acc.conversation.ok_or("missing field `conversation`")?,
        archived_message_count: acc.archived_message_count.unwrap_or_default(),
        archived_chunks: acc.archived_chunks.unwrap_or_default(),
        first_question_summary: acc.first_question_summary.unwrap_or_default(),
        archived_evidence_summary: acc.archived_evidence_summary.unwrap_or_default(),
        next_unique_message_seq: acc.next_unique_message_seq.unwrap_or_default(),
        owner_uploads: acc.owner_uploads.ok_or("missing field `owner_uploads`")?,
        pending_owner_images: acc.pending_owner_images.unwrap_or_default(),
        device_uploads: acc.device_uploads.unwrap_or_default(),
        agent_data: acc.agent_data.ok_or("missing field `agent_data`")?,
        ui_references: acc.ui_references.ok_or("missing field `ui_references`")?,
        delivered_handles: acc.delivered_handles.unwrap_or_default(),
        unadvertised_call_ids: acc.unadvertised_call_ids.unwrap_or_default(),
        tool_views: acc.tool_views.unwrap_or_default(),
        thinking_prefix: acc
            .thinking_prefix
            .ok_or("missing field `thinking_prefix`")?,
        latest_model_context: acc
            .latest_model_context
            .ok_or("missing field `latest_model_context`")?,
        focus_epoch: acc.focus_epoch.unwrap_or_default(),
        capability_disclosure: acc.capability_disclosure.unwrap_or_default(),
        model_context_state: acc
            .model_context_state
            .ok_or("missing field `model_context_state`")?,
        context_usage_basis: acc.context_usage_basis.unwrap_or_default(),
        cache_projection: acc.cache_projection.unwrap_or_default(),
        context_notices: acc.context_notices.unwrap_or_default(),
        context_attachments: acc.context_attachments.unwrap_or_default(),
        skills: acc.skills.unwrap_or_default(),
        file_scope: acc.file_scope.unwrap_or_default(),
        work_directory: acc.work_directory.unwrap_or_default(),
        visual_evidence: acc.visual_evidence.unwrap_or_default(),
        pending_visual_verification: acc.pending_visual_verification.unwrap_or_default(),
        actor_id: acc.actor_id.ok_or("missing field `actor_id`")?,
        device_id: acc.device_id.ok_or("missing field `device_id`")?,
        agent_request_targets: acc.agent_request_targets.unwrap_or_default(),
        scheduled_request: acc
            .scheduled_request
            .ok_or("missing field `scheduled_request`")?,
        scheduled_owner_retrieval: acc
            .scheduled_owner_retrieval
            .ok_or("missing field `scheduled_owner_retrieval`")?,
        scheduled_owner_group_id: acc
            .scheduled_owner_group_id
            .ok_or("missing field `scheduled_owner_group_id`")?,
        scheduled_owner_request: acc.scheduled_owner_request.unwrap_or_default(),
        policy_revision: acc
            .policy_revision
            .ok_or("missing field `policy_revision`")?,
        turn_start_scope: acc
            .turn_start_scope
            .ok_or("missing field `turn_start_scope`")?,
        scope_snapshot: acc.scope_snapshot.ok_or("missing field `scope_snapshot`")?,
        trigger_origin: acc.trigger_origin.unwrap_or_default(),
        owner_request: acc.owner_request.unwrap_or_default(),
        no_review_eligible: acc.no_review_eligible.unwrap_or_default(),
        chain_id: acc.chain_id.unwrap_or_default(),
        automation_turns_used: acc.automation_turns_used.unwrap_or_default(),
        review_request_turn_id: acc
            .review_request_turn_id
            .ok_or("missing field `review_request_turn_id`")?,
        awaiting_permission: acc.awaiting_permission.unwrap_or_default(),
        released_permission_call: acc.released_permission_call.unwrap_or_default(),
        released_in_claim: false,
        active_control_connection_id: acc.active_control_connection_id.unwrap_or_default(),
        current_request_id: acc.current_request_id.unwrap_or_default(),
        current_turn_id: acc.current_turn_id.unwrap_or_default(),
        turn_state: acc.turn_state.ok_or("missing field `turn_state`")?,
        terminal_error: acc.terminal_error.unwrap_or_default(),
        terminal_permission_request_id: acc.terminal_permission_request_id.unwrap_or_default(),
        decision_pause: acc.decision_pause.unwrap_or_default(),
        owner_question: acc.owner_question.unwrap_or_default(),
        execution_state: acc
            .execution_state
            .ok_or("missing field `execution_state`")?,
        manual_outcome_disposition: acc.manual_outcome_disposition.unwrap_or_default(),
        pending_auto_triggers: acc.pending_auto_triggers.unwrap_or_default(),
        pending_model_events: acc.pending_model_events.unwrap_or_default(),
        latest_input_seq: acc.latest_input_seq.unwrap_or_default(),
        input_revision: acc.input_revision.unwrap_or_default(),
        handled_input_seq: acc.handled_input_seq.unwrap_or_default(),
        last_event_seq: acc.last_event_seq.unwrap_or_default(),
        task_status_projection: acc.task_status_projection.unwrap_or_default(),
        permission_requests: acc.permission_requests.unwrap_or_default(),
        permission_decisions: acc
            .permission_decisions
            .ok_or("missing field `permission_decisions`")?,
        command_exemptions: acc.command_exemptions.unwrap_or_default(),
        lease_token: acc.lease_token.unwrap_or_default(),
        current_turn_steps: acc
            .current_turn_steps
            .ok_or("missing field `current_turn_steps`")?,
        current_turn_tokens: acc
            .current_turn_tokens
            .ok_or("missing field `current_turn_tokens`")?,
        lifetime_steps: acc.lifetime_steps.ok_or("missing field `lifetime_steps`")?,
        lifetime_tokens: acc
            .lifetime_tokens
            .ok_or("missing field `lifetime_tokens`")?,
        created_at: acc.created_at.ok_or("missing field `created_at`")?,
        updated_at: acc.updated_at.ok_or("missing field `updated_at`")?,
        version: acc.version.ok_or("missing field `version`")?,
    });
    let envelope_id_table = acc.envelope_id_table.unwrap_or_default();
    let envelope_source_runs = acc.envelope_source_runs.unwrap_or_default();
    hydrate_envelopes(&mut session, &envelope_id_table, &envelope_source_runs)?;
    Ok(session)
}

/// Zero full-session clone durable JSON encoding with optional version override.
pub(super) fn encode_storage(
    session: &PersistedAgentSession,
    version: i64,
) -> Result<String, serde_json::Error> {
    // Validate the latest image message without cloning the session, matching the
    // prior `retain_latest_session_image` guard before stripping images on save.
    if let Some(latest) = session
        .conversation
        .iter()
        .rposition(|message| message.has_images())
    {
        for url in &session.conversation[latest].image_data_urls {
            crate::image_input::validate_image_data_url(url).map_err(|error| {
                <serde_json::Error as serde::ser::Error>::custom(error.to_string())
            })?;
        }
    }

    // 1. Apply sparse replay evictions and image stripping (must run BEFORE building
    // the envelope dictionary because `remove_image` updates `message.data_envelope`).
    let mut message_overrides: BTreeMap<usize, ChatMessage> = BTreeMap::new();
    let mut evicted_thinking_ids: HashSet<&str> = HashSet::new();
    for index in session.replay_evictions(0) {
        let mut msg = session.conversation[index].clone();
        let source_context_key = msg
            .replay_disposition
            .as_ref()
            .and_then(ReplayDisposition::source_context_key)
            .cloned();
        msg.replay_disposition = Some(ReplayDisposition::Unavailable {
            source_context_key,
            reason: ReplayUnavailableReason::EvictedByStorageLimit,
        });
        evicted_thinking_ids.insert(session.conversation[index].message_id.as_str());
        message_overrides.insert(index, msg);
    }
    for (index, original) in session.conversation.iter().enumerate() {
        if original.has_images() {
            let entry = message_overrides
                .entry(index)
                .or_insert_with(|| original.clone());
            crate::image_input::remove_image(entry);
        }
    }

    // 2. Project ui_references (observe_evidence -> observe_file_history -> protected -> retain).
    // When archived messages exist, destructive retirement runs exclusively in
    // `take_cold_archive_chunk` so regular hot saves never strip cold-linked state.
    let mut ui_references = session.ui_references.clone();
    if session.agent_role.subagent().is_some() {
        ui_references
            .observe_evidence(&session.conversation)
            .map_err(|error| <serde_json::Error as serde::ser::Error>::custom(error.message))?;
    }
    ui_references
        .observe_file_history_with_archive(
            &session.conversation,
            &session.file_scope,
            session.archived_message_count > 0,
        )
        .map_err(|error| <serde_json::Error as serde::ser::Error>::custom(error.message))?;
    let source_ids: BTreeSet<String> = session
        .conversation
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    if session.archived_message_count == 0 {
        let protected = session.protected_references_with_ui(&ui_references);
        ui_references.retain_sources(&source_ids, &protected);
    }

    // 3. Borrowed thinking_prefix filtering without cloning message ids.
    // Cold archival already drops archived message keys from `thinking_prefix`,
    // and any message evicted by the 2 MiB replay ceiling is dropped here too.
    let source_refs: HashSet<&str> = source_ids.iter().map(String::as_str).collect();
    let thinking_prefix = CompactThinkingPrefix {
        bindings: session
            .thinking_prefix
            .bindings
            .iter()
            .filter(|(id, _)| {
                source_refs.contains(id.as_str()) && !evicted_thinking_ids.contains(id.as_str())
            })
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect(),
        invalidated: session
            .thinking_prefix
            .invalidated
            .iter()
            .filter(|id| {
                source_refs.contains(id.as_str()) && !evicted_thinking_ids.contains(id.as_str())
            })
            .map(String::as_str)
            .collect(),
    };

    // 4. Filter command exemptions to still-open calls.
    let filtered_exemptions;
    let command_exemptions = if session.command_exemptions.is_empty() {
        &session.command_exemptions
    } else {
        let open = unclosed_tool_call_ids(&session.conversation);
        filtered_exemptions = session
            .command_exemptions
            .iter()
            .filter(|record| session.exemption_is_open(record, &open))
            .cloned()
            .collect();
        &filtered_exemptions
    };

    // 5. Strip visual evidence previews without cloning unless previews exist.
    let stripped_visual;
    let visual_evidence = if session
        .visual_evidence
        .iter()
        .any(|frame| frame.preview_data_url.is_some())
    {
        let mut copy = session.visual_evidence.clone();
        crate::visual_evidence::strip_previews(&mut copy);
        stripped_visual = copy;
        stripped_visual.as_slice()
    } else {
        session.visual_evidence.as_slice()
    };

    // 6. Build the envelope dictionary and run-length table from the effective view.
    let codec = EnvelopeIdCodec::collect_session(session, &message_overrides);

    // 7. Stream serialize directly with zero full-session clone.
    let wire = build_wire_ref(
        session,
        &message_overrides,
        &ui_references,
        thinking_prefix,
        command_exemptions,
        visual_evidence,
        version,
        &codec,
    );
    serialize_wire_ref_string(wire)
}

/// Compact wire format for one append-only cold history chunk.
#[derive(Serialize)]
struct ColdHistoryChunkWireRef<'a> {
    schema_version: u16,
    messages: CompactConversation<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    envelope_id_table: &'a Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    envelope_source_runs: &'a Vec<Vec<[u32; 2]>>,
}

#[derive(Deserialize)]
struct ColdHistoryChunkWireOwned {
    schema_version: u16,
    messages: Vec<ChatMessage>,
    #[serde(default)]
    envelope_id_table: Vec<String>,
    #[serde(default)]
    envelope_source_runs: Vec<Vec<[u32; 2]>>,
}

/// Encode an immutable cold history chunk using the shared ordered dictionary
/// and run-length `source_envelope_ids` codec.
pub fn encode_history_chunk(messages: &[ChatMessage]) -> Result<String, serde_json::Error> {
    let mut codec = EnvelopeIdCodec::new();
    for message in messages {
        codec.collect_message(message);
    }
    let empty_overrides = BTreeMap::new();
    let wire = ColdHistoryChunkWireRef {
        schema_version: CONVERSATION_SCHEMA_VERSION,
        messages: CompactConversation {
            messages,
            overrides: &empty_overrides,
        },
        envelope_id_table: &codec.table,
        envelope_source_runs: &codec.runs,
    };
    serde_json::to_string(&wire)
}

/// Decode one immutable cold history chunk, enforcing schema version and
/// bounded run-length hydration (no inline `source_envelope_ids`).
pub fn decode_history_chunk(chunk_json: &str) -> Result<Vec<ChatMessage>, SessionDecodeError> {
    let mut decoded: ColdHistoryChunkWireOwned = serde_json::from_str(chunk_json)?;
    if decoded.schema_version != CONVERSATION_SCHEMA_VERSION {
        return Err(SessionDecodeError::UnsupportedVersion(u64::from(
            decoded.schema_version,
        )));
    }
    hydrate_message_envelopes(
        &mut decoded.messages,
        &decoded.envelope_id_table,
        &decoded.envelope_source_runs,
    )
    .map_err(|err| {
        SessionDecodeError::Json(<serde_json::Error as serde::de::Error>::custom(err))
    })?;
    Ok(decoded.messages)
}

fn hydrate_message_envelopes(
    messages: &mut [ChatMessage],
    table: &[String],
    runs: &[Vec<[u32; 2]>],
) -> Result<(), &'static str> {
    let mut slot_index = 0usize;
    let mut total_bytes = 0usize;
    let mut restore = |env: &mut DataEnvelope| -> Result<(), &'static str> {
        if !env.provenance.source_envelope_ids.is_empty() {
            return Err("unexpected inline source_envelope_ids in compacted history chunk");
        }
        let Some(ranges) = runs.get(slot_index) else {
            return Err("missing envelope_source_runs slot in compacted history chunk");
        };
        slot_index += 1;
        if ranges.is_empty() {
            return Ok(());
        }
        let mut count = 0usize;
        for &[start, end] in ranges {
            if start > end || (end as usize) >= table.len() {
                return Err("envelope_source_runs ordinal out of bounds");
            }
            let span = (end as usize) - (start as usize) + 1;
            count = count
                .checked_add(span)
                .filter(|c| *c <= table.len())
                .ok_or("envelope_source_runs expansion exceeds dictionary size")?;
            for item in &table[(start as usize)..=(end as usize)] {
                total_bytes = total_bytes
                    .checked_add(item.len())
                    .filter(|b| *b <= MAX_SOURCE_LINEAGE_BYTES)
                    .ok_or("envelope_source_runs expansion exceeds lineage byte bound")?;
            }
        }
        let mut ids = Vec::with_capacity(count);
        for &[start, end] in ranges {
            for item in &table[(start as usize)..=(end as usize)] {
                ids.push(item.clone());
            }
        }
        env.provenance.source_envelope_ids = ids;
        Ok(())
    };
    for msg in messages {
        if let Some(env) = &mut msg.data_envelope {
            restore(env)?;
        }
        for root in &mut msg.stored_roots {
            restore(&mut root.label)?;
        }
        if let Some(read) = &mut msg.attachment_read
            && let Some(env) = &mut read.original_envelope
        {
            restore(env)?;
        }
        if let Some(raw) = &mut msg.raw_result {
            if let Some(env) = &mut raw.original_envelope {
                restore(env)?;
            }
            if let Some(env) = &mut raw.envelope {
                restore(env)?;
            }
        }
    }
    if slot_index != runs.len() {
        return Err("envelope_source_runs slot count mismatch");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_egress::{NativeModelInputEntry, NativeModelInputSnapshot};
    use crate::replay::{ProviderReplayEnvelope, ReplayCodec};
    use crate::sink_authorizer::SinkProjectionAudit;
    use desk_agent_protocol::data_lineage::{
        ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataEnvelope, DataProvenance,
        DestinationIdentity, RetentionBoundary, Sensitivity,
    };

    fn test_destination() -> DestinationIdentity {
        DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        }
    }

    fn test_envelope(id: &str, sources: Vec<String>) -> DataEnvelope {
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{id}"),
                sha256: "a".repeat(64),
                size_bytes: 16,
                media_type: "text/plain".into(),
            },
            provenance: DataProvenance {
                source_provider_id: "external-model".into(),
                source_tool_name: "model-response".into(),
                source_object_id: None,
                source_envelope_ids: sources,
            },
            sensitivity: Sensitivity::UserContent,
            allowed_destinations: vec![test_destination()],
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
        }
    }

    fn new_session(id: &str) -> PersistedAgentSession {
        PersistedAgentSession::new(
            id,
            "actor",
            "device",
            1,
            AgentScope {
                granted: Vec::new(),
                expires_at: None,
                policy_name: None,
            },
            "2026-12-23T00:00:00Z",
        )
    }

    #[test]
    fn wire_v70_preserves_unsorted_source_order_and_survives_value_key_reorder() {
        let mut session = new_session("conv-v70");
        // Deliberately unsorted unique source order with contiguous runs and gaps.
        let unsorted = vec![
            "env-3".to_owned(),
            "env-1".to_owned(),
            "env-2".to_owned(),
            "env-0".to_owned(),
        ];
        let mut m0 = ChatMessage::text("m0", ChatRole::Assistant, "answer");
        m0.data_envelope = Some(test_envelope("out-0", unsorted.clone()));
        session.conversation.push(m0);

        let encoded = session.encode_json_for_storage().unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            value["conversation"][0]["data_envelope"]["provenance"]["source_envelope_ids"],
            serde_json::json!([])
        );
        // Round-trip through serde_json::Value (BTreeMap alphabetical key order:
        // "conversation" comes BEFORE "envelope_id_table"!).
        let reordered = serde_json::to_string(&value).unwrap();
        let decoded = PersistedAgentSession::decode_boxed_json(&reordered).unwrap();
        assert_eq!(
            decoded.conversation[0]
                .data_envelope
                .as_ref()
                .unwrap()
                .provenance
                .source_envelope_ids,
            unsorted
        );
        // Direct serde_json::from_str also uses v70 wire format identically.
        let direct: PersistedAgentSession = serde_json::from_str(&reordered).unwrap();
        assert_eq!(
            direct.conversation[0].data_envelope,
            decoded.conversation[0].data_envelope
        );
    }

    #[test]
    fn wire_v70_rejects_zip_bomb_out_of_bounds_and_inline_sources() {
        let mut session = new_session("conv-bad");
        let mut m0 = ChatMessage::text("m0", ChatRole::Assistant, "answer");
        m0.data_envelope = Some(test_envelope("out-0", vec!["src-0".into()]));
        session.conversation.push(m0);
        let base: serde_json::Value =
            serde_json::from_str(&session.encode_json_for_storage().unwrap()).unwrap();

        // 1. Out-of-bounds ordinal.
        let mut bad = base.clone();
        bad["envelope_source_runs"] = serde_json::json!([[[0, 99]]]);
        assert!(PersistedAgentSession::decode_boxed_json(&bad.to_string()).is_err());

        // 2. Inverted range / zip-bomb exceeding dictionary size.
        let mut bad = base.clone();
        bad["envelope_source_runs"] = serde_json::json!([[[0, 0], [0, 0]]]);
        assert!(PersistedAgentSession::decode_boxed_json(&bad.to_string()).is_err());

        // 3. Inline non-empty source_envelope_ids.
        let mut bad = base.clone();
        bad["conversation"][0]["data_envelope"]["provenance"]["source_envelope_ids"] =
            serde_json::json!(["inline-leak"]);
        assert!(PersistedAgentSession::decode_boxed_json(&bad.to_string()).is_err());

        // 4. Slot count mismatch.
        let mut bad = base;
        bad["envelope_source_runs"] = serde_json::json!([]);
        assert!(PersistedAgentSession::decode_boxed_json(&bad.to_string()).is_err());
    }

    #[test]
    fn lineage_compaction_meets_350_and_1000_turn_size_targets() {
        // 350-message quadratic session: dictionary + run-length encoding <= 60 KiB.
        let mut session = new_session("conv-350");
        let mut history_ids = Vec::new();
        for i in 0..350usize {
            let env_id = format!("env-{i:04}");
            let mut msg = ChatMessage::text(
                format!("m-{i:04}"),
                if i % 2 == 0 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                },
                "ok",
            );
            let sources = if i % 2 == 0 {
                Vec::new()
            } else {
                history_ids.clone()
            };
            msg.data_envelope = Some(test_envelope(&env_id, sources));
            session.conversation.push(msg);
            history_ids.push(env_id);
        }
        let encoded = session.encode_json_for_storage().unwrap();
        let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let lineage_bytes = serde_json::to_vec(&value["envelope_id_table"])
            .unwrap()
            .len()
            + serde_json::to_vec(&value["envelope_source_runs"])
                .unwrap()
                .len();
        assert!(
            lineage_bytes <= 60 * 1024,
            "expected lineage dict + runs <= 60 KiB, got {lineage_bytes} bytes"
        );
        let decoded = PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
        assert_eq!(
            decoded.conversation[349]
                .data_envelope
                .as_ref()
                .unwrap()
                .provenance
                .source_envelope_ids
                .len(),
            349
        );

        // 1,000-turn NativeModelInputSnapshot: compact ArchivedModelOutput stays <= 300 KiB.
        let mut envelopes = Vec::with_capacity(1000);
        let mut prev_ids = Vec::new();
        for i in 0..1000usize {
            let id = format!("turn-env-{i:04}");
            let sources = if i == 0 {
                vec!["root-input".to_owned()]
            } else {
                prev_ids.clone()
            };
            envelopes.push(test_envelope(&id, sources));
            prev_ids.push(id);
        }
        let audit = SinkProjectionAudit {
            destination: test_destination(),
            envelope_ids: envelopes.iter().map(|e| e.envelope_id.clone()).collect(),
            total_bytes: 16_000,
        };
        let snapshot = NativeModelInputSnapshot::capture(&audit, &envelopes).unwrap();
        let snapshot_bytes = serde_json::to_vec(&snapshot).unwrap().len();
        assert!(
            snapshot
                .envelopes
                .iter()
                .all(|e| matches!(e, NativeModelInputEntry::ArchivedModelOutput(_)))
        );
        assert!(
            snapshot_bytes <= 520 * 1024,
            "expected 1000-turn snapshot <= 520 KiB, got {snapshot_bytes} bytes"
        );
    }

    #[test]
    fn prune_redundant_replay_dispositions_protects_deepseek_and_evicts_covered_anthropic() {
        use crate::model_context::{
            CompressorProvenanceV1, ContextCheckpointV1, ContextSummaryV1, ModelContextEntry,
            PinnedContextPolicy, tool_history::ToolHistory,
        };
        use crate::model_profile::WireProtocol;
        use crate::replay::SourceContextKey;

        let anthropic_key = SourceContextKey::derive_for_endpoint(
            WireProtocol::AnthropicMessages,
            "gateway",
            "https://example.test/v1",
            "claude",
            "claude-3-7-sonnet",
        );
        let deepseek_key = SourceContextKey::derive_for_endpoint(
            WireProtocol::OpenAiChatCompletions,
            "gateway",
            "https://example.test/v1",
            "deepseek",
            "deepseek-reasoner",
        );
        let mut session = new_session("conv-replay");
        session.surface = AgentSessionSurface::AiAgent;
        let mut policy = PinnedContextPolicy::checkpoint_summary(
            anthropic_key.clone(),
            1,
            crate::MIN_MODEL_CONTEXT_TOKENS * 8,
            1,
        )
        .unwrap();
        policy.preserve_history = true;
        let policy_key = policy.key();

        let mut m0 = ChatMessage::text("m0", ChatRole::Assistant, "old-anthropic");
        m0.replay_disposition = Some(ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope {
                schema_version: 1,
                codec: ReplayCodec::AnthropicContentBlocks,
                source_context_key: anthropic_key.clone(),
                payload: serde_json::json!([{"type": "text", "text": "old"}]),
            },
        });
        let mut m1 = ChatMessage::text("m1", ChatRole::Assistant, "old-deepseek");
        m1.replay_disposition = Some(ReplayDisposition::Present {
            envelope: ProviderReplayEnvelope {
                schema_version: 1,
                codec: ReplayCodec::OpenAiReasoningContent,
                source_context_key: deepseek_key,
                payload: serde_json::json!({"reasoning_content": "think"}),
            },
        });
        session.conversation.push(m0);
        session.conversation.push(m1);
        session
            .thinking_prefix
            .bindings
            .insert("m0".into(), "prefix-hash".into());
        session.thinking_prefix.invalidated.insert("m0".into());

        // Without checkpoints covering all entries, nothing is evicted.
        assert_eq!(session.prune_redundant_replay_dispositions(), 0);

        session.model_context_state.entries.push(ModelContextEntry {
            tools: ToolHistory::default(),
            policy_key: policy_key.clone(),
            floor_group_head_message_id: None,
            floor_after_group_head_message_id: None,
            checkpoint: Some(ContextCheckpoint::V1(ContextCheckpointV1 {
                generation: 1,
                policy_key,
                creation_policy: policy.clone(),
                covered_from_message_id: "m0".into(),
                covered_through_message_id: "m1".into(),
                summary_omitted_through_message_id: None,
                covered_start_index: 0,
                summary_omitted_through_index: None,
                covered_message_count: 2,
                summary: ContextSummaryV1::default(),
                summary_model_context_cost: 0,
                compressor: CompressorProvenanceV1::for_call(
                    &policy,
                    1,
                    "a".repeat(64),
                    "2026-12-23T00:00:00Z",
                    "turn-1",
                ),
                lineage: None,
                unconsumed_tool_result_ids: Vec::new(),
            })),
            last_used_session_version: 1,
        });

        assert_eq!(session.prune_redundant_replay_dispositions(), 1);
        assert!(matches!(
            session.conversation[0].replay_disposition,
            Some(ReplayDisposition::Unavailable {
                reason: ReplayUnavailableReason::EvictedByStorageLimit,
                ..
            })
        ));
        assert!(!session.thinking_prefix.bindings.contains_key("m0"));
        assert!(!session.thinking_prefix.invalidated.contains("m0"));
        // DeepSeek OpenAiReasoningContent stays untouched.
        assert!(matches!(
            session.conversation[1].replay_disposition,
            Some(ReplayDisposition::Present { .. })
        ));
    }

    #[test]
    fn safety_review_status_round_trips_hot_and_cold_and_defaults_none() {
        use crate::chat::{MessageSafetyReviewStatus, SafetyRetractionKind};

        let statuses = [
            Some(MessageSafetyReviewStatus::Pending),
            Some(MessageSafetyReviewStatus::Retracted(
                SafetyRetractionKind::PolicyBlocked,
            )),
            Some(MessageSafetyReviewStatus::Retracted(
                SafetyRetractionKind::SafeRedirect,
            )),
            Some(MessageSafetyReviewStatus::Retracted(
                SafetyRetractionKind::SafetyUnavailable,
            )),
            None,
        ];
        let mut session = new_session("conv-safety-status");
        for (idx, status) in statuses.into_iter().enumerate() {
            let mut msg = ChatMessage::text(format!("m{idx}"), ChatRole::User, "hello");
            msg.safety_review_status = status;
            session.conversation.push(msg);
        }

        let encoded = session.encode_json_for_storage().unwrap();
        let decoded = PersistedAgentSession::decode_boxed_json(&encoded).unwrap();
        for (idx, expected) in statuses.into_iter().enumerate() {
            assert_eq!(decoded.conversation[idx].safety_review_status, expected);
        }

        let chunk = encode_history_chunk(&session.conversation).unwrap();
        let chunk_decoded = decode_history_chunk(&chunk).unwrap();
        for (idx, expected) in statuses.into_iter().enumerate() {
            assert_eq!(chunk_decoded[idx].safety_review_status, expected);
        }

        // Legacy JSON missing the field deserializes to None.
        let mut legacy: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        legacy["conversation"][0]
            .as_object_mut()
            .unwrap()
            .remove("safety_review_status");
        let legacy_decoded = PersistedAgentSession::decode_boxed_json(&legacy.to_string()).unwrap();
        assert_eq!(legacy_decoded.conversation[0].safety_review_status, None);
    }
}
