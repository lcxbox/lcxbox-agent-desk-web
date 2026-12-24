//! Accepted-output proofs share one copy of each growing metadata item per
//! conversation, so stored bytes stay proportional to what each call adds.
//! Fingerprints keep covering the complete rebuilt proof. Readers that only
//! need an unchanged parent's identity use its head and never load the items.

use crate::{
    AgentStoreError,
    entity::{agent_model_input_item as item, agent_model_output as archived},
};
use desk_agent_protocol::{ai_agent::source::SourceUsePolicy, data_lineage::DataEnvelope};
use desk_diagnose_core::{
    ai_agent::{
        output_archive::ArchivedAgentOutput, seam::AgentReadRoot,
        source_registry::NativeDerivedInputPolicy,
    },
    model_egress::model_output_label_sha256,
};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, QuerySelect,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Each kind is one list inside the serialized proof. Optional lists are
/// omitted from the proof while empty.
const LISTS: [(i16, &[&str], bool); 6] = [
    (1, &["sources", "input_snapshot", "envelopes"], false),
    (2, &["sources", "input_snapshot", "exports"], false),
    (3, &["input_policies", "leaves"], false),
    (4, &["input_policy_graph", "parents"], false),
    (5, &["sources", "input_snapshot", "stored_roots"], true),
    (6, &["input_policies", "stored_leaves"], true),
];

const INVALID: AgentStoreError = AgentStoreError::Invalid("invalid stored output proof");

/// The list at `path`; `None` only for an omitted optional list.
fn list_mut<'a>(
    value: &'a mut Value,
    path: &[&str],
    optional: bool,
) -> Result<Option<&'a mut Value>, AgentStoreError> {
    match path.iter().try_fold(value, |value, key| value.get_mut(key)) {
        Some(list) => Ok(Some(list)),
        None if optional => Ok(None),
        None => Err(INVALID),
    }
}

/// Contiguous ordinals become one `[first, last]` pair; order is preserved.
fn ranges(ordinals: &[i64]) -> Vec<(i64, i64)> {
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for ordinal in ordinals {
        match ranges.last_mut() {
            Some((_, last)) if last.checked_add(1) == Some(*ordinal) => *last = *ordinal,
            _ => ranges.push((*ordinal, *ordinal)),
        }
    }
    ranges
}

/// A proof ready to store. New items are inserted when the archive is finalized.
pub struct EncodedProof {
    pub proof_json: String,
    pub parent_summary_json: String,
    pub new_items: Vec<item::Model>,
}

impl EncodedProof {
    pub fn item_bytes(&self) -> Result<i64, AgentStoreError> {
        self.new_items.iter().try_fold(0_i64, |total, row| {
            total
                .checked_add(item_metadata_bytes(row)?)
                .ok_or(AgentStoreError::Capacity)
        })
    }
}

pub fn item_metadata_bytes(row: &item::Model) -> Result<i64, AgentStoreError> {
    [
        &row.actor_id,
        &row.conversation_id,
        &row.item_sha256,
        &row.item_json,
    ]
    .into_iter()
    .try_fold(2 * 8_usize, |size, field| size.checked_add(field.len()))
    .and_then(|size| i64::try_from(size).ok())
    .ok_or(AgentStoreError::Capacity)
}

/// The caller holds the conversation's writer fence, which also serializes ordinals.
pub async fn encode_on<C: ConnectionTrait>(
    db: &C,
    proof: &ArchivedAgentOutput,
) -> Result<EncodedProof, AgentStoreError> {
    let actor = &proof.source_set.actor_id;
    let conversation = &proof.source_set.consumer_conversation_id;
    let mut value = serde_json::to_value(proof).map_err(|_| INVALID)?;
    let mut new_items = Vec::new();
    for (kind, path, optional) in LISTS {
        let Some(list) = list_mut(&mut value, path, optional)? else {
            continue;
        };
        let entries = list.as_array().ok_or(INVALID)?;
        if entries.is_empty() {
            *list = serde_json::json!([]);
            continue;
        }
        let mut prepared = Vec::with_capacity(entries.len());
        let mut unique_shas = std::collections::BTreeSet::new();
        for entry in entries {
            let item_json = serde_json::to_string(entry).map_err(|_| INVALID)?;
            let item_sha256 = format!("{:x}", Sha256::digest(item_json.as_bytes()));
            unique_shas.insert(item_sha256.clone());
            prepared.push((item_json, item_sha256));
        }
        let max_ordinal: Option<i64> = item::Entity::find()
            .select_only()
            .expr(item::Column::Ordinal.max())
            .filter(item::Column::ActorId.eq(actor))
            .filter(item::Column::ConversationId.eq(conversation))
            .filter(item::Column::Kind.eq(kind))
            .into_tuple::<Option<i64>>()
            .one(db)
            .await?
            .flatten();
        let mut next = max_ordinal.unwrap_or(0);
        let mut known: BTreeMap<String, i64> = BTreeMap::new();
        let sha_vec: Vec<String> = unique_shas.into_iter().collect();
        for chunk in sha_vec.chunks(128) {
            for (sha, ordinal) in item::Entity::find()
                .select_only()
                .column(item::Column::ItemSha256)
                .column(item::Column::Ordinal)
                .filter(item::Column::ActorId.eq(actor))
                .filter(item::Column::ConversationId.eq(conversation))
                .filter(item::Column::Kind.eq(kind))
                .filter(item::Column::ItemSha256.is_in(chunk.to_vec()))
                .into_tuple::<(String, i64)>()
                .all(db)
                .await?
            {
                known.insert(sha, ordinal);
            }
        }
        let mut ordinals = Vec::with_capacity(prepared.len());
        for (item_json, item_sha256) in prepared {
            let ordinal = match known.get(&item_sha256) {
                Some(ordinal) => *ordinal,
                None => {
                    next = next.checked_add(1).ok_or(AgentStoreError::Capacity)?;
                    known.insert(item_sha256.clone(), next);
                    new_items.push(item::Model {
                        id: 0,
                        actor_id: actor.clone(),
                        conversation_id: conversation.clone(),
                        kind,
                        ordinal: next,
                        item_sha256,
                        item_json,
                    });
                    next
                }
            };
            ordinals.push(ordinal);
        }
        *list = serde_json::to_value(ranges(&ordinals)).map_err(|_| INVALID)?;
    }
    Ok(EncodedProof {
        proof_json: serde_json::to_string(&value).map_err(|_| INVALID)?,
        parent_summary_json: ParentSummary::from_proof(proof).encode()?,
        new_items,
    })
}

pub async fn insert_items_on<C: ConnectionTrait>(
    db: &C,
    rows: Vec<item::Model>,
) -> Result<(), AgentStoreError> {
    if rows.is_empty() {
        return Ok(());
    }
    let models: Vec<item::ActiveModel> = rows
        .into_iter()
        .map(|row| item::ActiveModel {
            actor_id: Set(row.actor_id),
            conversation_id: Set(row.conversation_id),
            kind: Set(row.kind),
            ordinal: Set(row.ordinal),
            item_sha256: Set(row.item_sha256),
            item_json: Set(row.item_json),
            ..Default::default()
        })
        .collect();
    for chunk in models.chunks(100) {
        item::Entity::insert_many(chunk.to_vec())
            .exec_without_returning(db)
            .await?;
    }
    Ok(())
}

/// Rebuild the proof without validating it; the caller checks its fingerprint.
pub async fn decode_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
    proof_json: &str,
) -> Result<ArchivedAgentOutput, AgentStoreError> {
    let mut value: Value = serde_json::from_str(proof_json).map_err(|_| INVALID)?;
    for (kind, path, optional) in LISTS {
        let Some(list) = list_mut(&mut value, path, optional)? else {
            continue;
        };
        let ranges: Vec<(i64, i64)> = serde_json::from_value(list.take()).map_err(|_| INVALID)?;
        let mut entries = Vec::new();
        if let (Some(first), Some(last)) = (
            ranges.iter().map(|range| range.0).min(),
            ranges.iter().map(|range| range.1).max(),
        ) {
            let rows: BTreeMap<i64, String> = item::Entity::find()
                .select_only()
                .column(item::Column::Ordinal)
                .column(item::Column::ItemJson)
                .filter(item::Column::ActorId.eq(actor))
                .filter(item::Column::ConversationId.eq(conversation))
                .filter(item::Column::Kind.eq(kind))
                .filter(item::Column::Ordinal.between(first, last))
                .into_tuple::<(i64, String)>()
                .all(db)
                .await?
                .into_iter()
                .collect();
            for (start, end) in ranges {
                if start > end {
                    return Err(INVALID);
                }
                for ordinal in start..=end {
                    let raw = rows.get(&ordinal).ok_or(INVALID)?;
                    entries.push(serde_json::from_str::<Value>(raw).map_err(|_| INVALID)?);
                }
            }
        }
        *list = Value::Array(entries);
    }
    serde_json::from_value(value).map_err(|_| INVALID)
}

/// Removes every item once no archive in the conversation can reference them.
pub async fn collect_items_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
) -> Result<i64, AgentStoreError> {
    let expr = match db.get_database_backend() {
        sea_orm::DatabaseBackend::Postgres => sea_orm::sea_query::Expr::cust(
            "CAST(COALESCE(SUM(16 + octet_length(actor_id) + octet_length(conversation_id) + octet_length(item_sha256) + octet_length(item_json)), 0) AS BIGINT)",
        ),
        _ => sea_orm::sea_query::Expr::cust(
            "COALESCE(SUM(16 + LENGTH(CAST(actor_id AS BLOB)) + LENGTH(CAST(conversation_id AS BLOB)) + LENGTH(CAST(item_sha256 AS BLOB)) + LENGTH(CAST(item_json AS BLOB))), 0)",
        ),
    };
    let refund = item::Entity::find()
        .select_only()
        .expr(expr)
        .filter(item::Column::ActorId.eq(actor))
        .filter(item::Column::ConversationId.eq(conversation))
        .into_tuple::<i64>()
        .one(db)
        .await?
        .unwrap_or(0);
    if refund < 0 {
        return Err(AgentStoreError::Capacity);
    }
    item::Entity::delete_many()
        .filter(item::Column::ActorId.eq(actor))
        .filter(item::Column::ConversationId.eq(conversation))
        .exec(db)
        .await?;
    Ok(refund)
}

/// Fields a later call needs from a parent and that no indexed column holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParentSummary {
    pub source_contract_revision: u64,
    pub policy_revision: u64,
    pub retained_policy: Option<SourceUsePolicy>,
    pub retained_roots: Vec<AgentReadRoot>,
}

impl ParentSummary {
    pub fn from_proof(proof: &ArchivedAgentOutput) -> Self {
        Self {
            source_contract_revision: proof.source_set.context.source_contract_revision,
            policy_revision: proof.source_set.context.policy_revision,
            retained_policy: proof.retained_policy.clone(),
            retained_roots: proof.retained_roots.clone(),
        }
    }

    fn encode(&self) -> Result<String, AgentStoreError> {
        serde_json::to_string(self).map_err(|_| INVALID)
    }
}

/// Complete-proof readers call this, so a changed summary is detected there.
pub fn summary_matches(proof: &ArchivedAgentOutput, raw: &str) -> bool {
    ParentSummary::from_proof(proof)
        .encode()
        .is_ok_and(|expected| expected == raw)
}

/// An accepted parent without its proof body or items.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct ArchiveHead {
    pub actor_id: String,
    pub conversation_id: String,
    pub device_ref: String,
    pub physical_call_id: String,
    pub output_envelope_id: String,
    pub output_digest_sha256: String,
    pub output_label_sha256: String,
    pub actor_input_seq: i64,
    pub input_revision: i64,
    pub completed_at_ms: i64,
    pub parent_summary_json: String,
}

impl ArchiveHead {
    pub fn summary(&self) -> Result<ParentSummary, AgentStoreError> {
        serde_json::from_str(&self.parent_summary_json).map_err(|_| INVALID)
    }

    /// Equal to `NativeDerivedInputPolicy::from_archive` for the same accepted proof.
    pub fn reference(&self) -> Result<NativeDerivedInputPolicy, AgentStoreError> {
        let summary = self.summary()?;
        let reference = NativeDerivedInputPolicy {
            actor_id: self.actor_id.clone(),
            conversation_id: self.conversation_id.clone(),
            physical_call_id: self.physical_call_id.clone(),
            output_envelope_id: self.output_envelope_id.clone(),
            output_digest_sha256: self.output_digest_sha256.clone(),
            output_label_sha256: self.output_label_sha256.clone(),
            actor_input_seq: u64::try_from(self.actor_input_seq).map_err(|_| INVALID)?,
            input_revision: u64::try_from(self.input_revision).map_err(|_| INVALID)?,
            source_contract_revision: summary.source_contract_revision,
            policy_revision: summary.policy_revision,
            text_policy: summary.retained_policy,
        };
        reference.validate().map_err(AgentStoreError::Invalid)?;
        Ok(reference)
    }
}

fn head_query() -> sea_orm::Select<archived::Entity> {
    archived::Entity::find()
        .select_only()
        .column(archived::Column::ActorId)
        .column(archived::Column::ConversationId)
        .column(archived::Column::DeviceRef)
        .column(archived::Column::PhysicalCallId)
        .column(archived::Column::OutputEnvelopeId)
        .column(archived::Column::OutputDigestSha256)
        .column(archived::Column::OutputLabelSha256)
        .column(archived::Column::ActorInputSeq)
        .column(archived::Column::InputRevision)
        .column(archived::Column::CompletedAtMs)
        .column(archived::Column::ParentSummaryJson)
}

/// Short-field lookup by `(conversation_id, output_envelope_id, output_digest_sha256)`
/// verified against `output_label_sha256`.
pub async fn find_head_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    output: &DataEnvelope,
) -> Result<Option<ArchiveHead>, AgentStoreError> {
    let rows = head_query()
        .filter(archived::Column::ConversationId.eq(conversation))
        .filter(archived::Column::OutputEnvelopeId.eq(&output.envelope_id))
        .filter(
            archived::Column::OutputDigestSha256.eq(output.content_sha256().unwrap_or_default()),
        )
        .order_by_asc(archived::Column::Id)
        .limit(2)
        .into_model::<ArchiveHead>()
        .all(db)
        .await?;
    if rows.len() > 1 {
        return Err(AgentStoreError::Inaccessible);
    }
    let Some(head) = rows.into_iter().next() else {
        return Ok(None);
    };
    let label = model_output_label_sha256(output).map_err(AgentStoreError::Invalid)?;
    if head.output_label_sha256 != label {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(Some(head))
}

const HEAD_QUERY_CHUNK_SIZE: usize = 256;

/// Batch lookup of accepted-output heads aligned 1:1 with `outputs`.
pub async fn find_heads_by_envelopes_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    outputs: &[&DataEnvelope],
) -> Result<Vec<Option<ArchiveHead>>, AgentStoreError> {
    let mut triples = Vec::with_capacity(outputs.len());
    for output in outputs {
        let label = model_output_label_sha256(output).map_err(AgentStoreError::Invalid)?;
        triples.push((
            output.envelope_id.as_str(),
            output.content_sha256().unwrap_or_default(),
            label,
        ));
    }
    find_heads_by_triples_on(db, conversation, &triples).await
}

/// Batch lookup of accepted-output heads aligned 1:1 with `entries`.
pub async fn find_heads_by_entries_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    entries: &[&desk_diagnose_core::model_egress::NativeModelInputEntry],
) -> Result<Vec<Option<ArchiveHead>>, AgentStoreError> {
    let mut triples = Vec::with_capacity(entries.len());
    for entry in entries {
        let label = entry
            .output_label_sha256()
            .map_err(AgentStoreError::Invalid)?;
        triples.push((
            entry.envelope_id(),
            entry.content_sha256().unwrap_or_default(),
            label,
        ));
    }
    find_heads_by_triples_on(db, conversation, &triples).await
}

async fn find_heads_by_triples_on<C: ConnectionTrait>(
    db: &C,
    conversation: &str,
    triples: &[(&str, &str, String)],
) -> Result<Vec<Option<ArchiveHead>>, AgentStoreError> {
    if triples.is_empty() {
        return Ok(Vec::new());
    }
    desk_diagnose_core::future::boxed(|| async move {
        let unique_envelopes: Vec<String> = triples
            .iter()
            .map(|(envelope_id, _, _)| *envelope_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut by_key: BTreeMap<(String, String), ArchiveHead> = BTreeMap::new();
        for chunk in unique_envelopes.chunks(HEAD_QUERY_CHUNK_SIZE) {
            let rows = head_query()
                .filter(archived::Column::ConversationId.eq(conversation))
                .filter(archived::Column::OutputEnvelopeId.is_in(chunk.to_vec()))
                .order_by_asc(archived::Column::Id)
                .into_model::<ArchiveHead>()
                .all(db)
                .await?;
            for head in rows {
                let key = (
                    head.output_envelope_id.clone(),
                    head.output_digest_sha256.clone(),
                );
                if by_key.insert(key, head).is_some() {
                    return Err(AgentStoreError::Inaccessible);
                }
            }
        }
        let mut resolved = Vec::with_capacity(triples.len());
        for (envelope_id, digest, label) in triples {
            let key = ((*envelope_id).to_owned(), (*digest).to_owned());
            match by_key.get(&key) {
                Some(head) if head.output_label_sha256 != *label => {
                    return Err(AgentStoreError::Inaccessible);
                }
                other => resolved.push(other.cloned()),
            }
        }
        Ok(resolved)
    })
    .await
}

pub async fn find_head_by_call_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
    physical_call_id: &str,
) -> Result<Option<ArchiveHead>, AgentStoreError> {
    Ok(head_query()
        .filter(archived::Column::ActorId.eq(actor))
        .filter(archived::Column::ConversationId.eq(conversation))
        .filter(archived::Column::PhysicalCallId.eq(physical_call_id))
        .into_model::<ArchiveHead>()
        .one(db)
        .await?)
}

/// Batch lookup of accepted-output heads keyed by `physical_call_id`.
pub async fn find_heads_by_calls_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
    physical_call_ids: &[&str],
) -> Result<BTreeMap<String, ArchiveHead>, AgentStoreError> {
    if physical_call_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    desk_diagnose_core::future::boxed(|| async move {
        let unique_calls: Vec<String> = physical_call_ids
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut by_call = BTreeMap::new();
        for chunk in unique_calls.chunks(HEAD_QUERY_CHUNK_SIZE) {
            let rows = head_query()
                .filter(archived::Column::ActorId.eq(actor))
                .filter(archived::Column::ConversationId.eq(conversation))
                .filter(archived::Column::PhysicalCallId.is_in(chunk.to_vec()))
                .into_model::<ArchiveHead>()
                .all(db)
                .await?;
            for head in rows {
                by_call.insert(head.physical_call_id.clone(), head);
            }
        }
        Ok(by_call)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_table::EntityTableExt;
    use sea_orm::{Database, Schema, TransactionTrait};

    #[tokio::test]
    async fn collect_items_matches_utf8_bytes_zero_rows_and_rollback() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(&schema.entity_table(item::Entity))
            .await
            .unwrap();

        assert_eq!(collect_items_on(&db, "a1", "c1").await.unwrap(), 0);

        let rows = vec![
            item::Model {
                id: 0,
                actor_id: "a1".into(),
                conversation_id: "c1".into(),
                kind: 1,
                ordinal: 1,
                item_sha256: "sha-1".into(),
                item_json: r#"{"text":"你好世界🚀"}"#.into(),
            },
            item::Model {
                id: 0,
                actor_id: "a1".into(),
                conversation_id: "c1".into(),
                kind: 1,
                ordinal: 2,
                item_sha256: "sha-2".into(),
                item_json: r#"{"text":"ascii"}"#.into(),
            },
        ];
        let expected: i64 = rows.iter().map(|r| item_metadata_bytes(r).unwrap()).sum();

        let txn = db.begin().await.unwrap();
        insert_items_on(&txn, rows.clone()).await.unwrap();
        txn.rollback().await.unwrap();
        assert_eq!(collect_items_on(&db, "a1", "c1").await.unwrap(), 0);

        insert_items_on(&db, rows).await.unwrap();
        let collected = collect_items_on(&db, "a1", "c1").await.unwrap();
        assert_eq!(collected, expected);
        assert_eq!(collect_items_on(&db, "a1", "c1").await.unwrap(), 0);
    }

    fn test_envelope(id: &str, digest_hex: &str, source_tool: &str) -> DataEnvelope {
        use desk_agent_protocol::data_lineage::{
            ContentRef, DATA_ENVELOPE_SCHEMA_VERSION, DataProvenance, DestinationIdentity,
            ExternalIssueAudience, RetentionBoundary, Sensitivity,
        };
        DataEnvelope {
            schema_version: DATA_ENVELOPE_SCHEMA_VERSION,
            envelope_id: id.into(),
            content: ContentRef::ImmutableBlob {
                blob_id: format!("blob-{id}"),
                sha256: digest_hex.into(),
                size_bytes: 16,
                media_type: "text/plain".into(),
            },
            sensitivity: Sensitivity::Public,
            retention: RetentionBoundary {
                expires_at_unix_ms: None,
                delete_with_run: false,
            },
            provenance: DataProvenance {
                source_provider_id: "p1".into(),
                source_tool_name: source_tool.into(),
                source_object_id: None,
                source_envelope_ids: Vec::new(),
            },
            allowed_destinations: vec![DestinationIdentity::ExternalIssue {
                connection_id: "conn-1".into(),
                instance_sha256: "a".repeat(64),
                account_id: 1,
                repository_id: 1,
                issue_id: 1,
                audience: ExternalIssueAudience::Public,
            }],
        }
    }

    fn test_archive_row(
        id: i64,
        actor: &str,
        conversation: &str,
        call_id: &str,
        env: &DataEnvelope,
    ) -> archived::ActiveModel {
        let digest = env.content_sha256().unwrap_or_default().to_owned();
        let label = model_output_label_sha256(env).unwrap();
        let summary = serde_json::to_string(&ParentSummary {
            source_contract_revision: 1,
            policy_revision: 1,
            retained_policy: None,
            retained_roots: Vec::new(),
        })
        .unwrap();
        archived::ActiveModel {
            id: Set(id),
            actor_id: Set(actor.into()),
            conversation_id: Set(conversation.into()),
            device_ref: Set("dev-1".into()),
            physical_call_id: Set(call_id.into()),
            output_envelope_id: Set(env.envelope_id.clone()),
            output_digest_sha256: Set(digest),
            output_label_sha256: Set(label),
            actor_input_seq: Set(1),
            input_revision: Set(1),
            input_recorded_at_ms: Set(1),
            statement_timezone: Set("UTC".into()),
            completed_at_ms: Set(1),
            proof_json: Set("{}".into()),
            parent_summary_json: Set(summary),
        }
    }

    #[tokio::test]
    async fn find_heads_batches_chunks_detects_duplicates_and_checks_each_label() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let schema = Schema::new(db.get_database_backend());
        db.execute(&schema.entity_table(archived::Entity))
            .await
            .unwrap();

        assert!(
            find_heads_by_envelopes_on(&db, "c1", &[])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            find_heads_by_calls_on(&db, "a1", "c1", &[])
                .await
                .unwrap()
                .is_empty()
        );

        let envs: Vec<DataEnvelope> = (0..300)
            .map(|i| test_envelope(&format!("env-{i:03}"), &format!("{i:064x}"), "tool"))
            .collect();
        for (idx, env) in envs.iter().enumerate() {
            archived::Entity::insert(test_archive_row(
                (idx + 1) as i64,
                "a1",
                "c1",
                &format!("call-{idx:03}"),
                env,
            ))
            .exec(&db)
            .await
            .unwrap();
        }
        let missing = test_envelope("env-missing", &"f".repeat(64), "tool");
        let mut refs: Vec<&DataEnvelope> = envs.iter().collect();
        refs.push(&missing);
        let heads = find_heads_by_envelopes_on(&db, "c1", &refs).await.unwrap();
        assert_eq!(heads.len(), 301);
        for (idx, head) in heads[..300].iter().enumerate() {
            assert_eq!(
                head.as_ref().unwrap().physical_call_id,
                format!("call-{idx:03}")
            );
        }
        assert!(heads[300].is_none());

        let call_ids: Vec<String> = (0..300).map(|i| format!("call-{i:03}")).collect();
        let mut call_refs: Vec<&str> = call_ids.iter().map(String::as_str).collect();
        call_refs.push("call-missing");
        let by_call = find_heads_by_calls_on(&db, "a1", "c1", &call_refs)
            .await
            .unwrap();
        assert_eq!(by_call.len(), 300);
        assert!(!by_call.contains_key("call-missing"));

        // Same envelope_id with a different digest must coexist cleanly.
        let alt_digest = test_envelope("env-000", &"b".repeat(64), "tool");
        archived::Entity::insert(test_archive_row(301, "a1", "c1", "call-alt", &alt_digest))
            .exec(&db)
            .await
            .unwrap();
        let pair = find_heads_by_envelopes_on(&db, "c1", &[&envs[0], &alt_digest])
            .await
            .unwrap();
        assert_eq!(pair[0].as_ref().unwrap().physical_call_id, "call-000");
        assert_eq!(pair[1].as_ref().unwrap().physical_call_id, "call-alt");

        // Duplicate (envelope_id, digest) rows at the tail of a chunk must fail closed.
        archived::Entity::insert(test_archive_row(302, "a1", "c1", "call-dup", &envs[299]))
            .exec(&db)
            .await
            .unwrap();
        let err = find_heads_by_envelopes_on(&db, "c1", &refs)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentStoreError::Inaccessible));
    }
}
