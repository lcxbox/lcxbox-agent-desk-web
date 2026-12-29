//! One bounded display projection per immutable native answer. No source body or grant.
use super::{AgentStoreError, signed};
use crate::entity::agent_citation as citation;
use desk_agent_protocol::ai_agent::{
    source::{AgentCitation, validate_source_id},
    user_instructions::AgentDataPolicy,
};
use desk_diagnose_core::ai_agent::citation::AnswerCitations;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect,
};
use std::collections::{BTreeMap, BTreeSet};

#[allow(clippy::too_many_arguments)]
pub fn new_row(
    actor: &str,
    conversation: &str,
    answer: &str,
    output: &str,
    projection: &AnswerCitations,
    recorded: u64,
    expiry: u64,
) -> Result<citation::Model, AgentStoreError> {
    let row = citation::Model {
        id: 0,
        actor_id: actor.into(),
        answer_message_id: answer.into(),
        answer_revision: 1,
        answer_conversation_id: conversation.into(),
        output_envelope_id: output.into(),
        citations_json: serde_json::to_string(&projection.citations)
            .map_err(|_| AgentStoreError::Invalid("invalid citation projection"))?,
        incomplete: projection.incomplete,
        created_at_ms: signed(recorded)?,
        expires_at_ms: signed(expiry)?,
    };
    validate(&row)?;
    Ok(row)
}

fn validate(row: &citation::Model) -> Result<Vec<AgentCitation>, AgentStoreError> {
    for id in [
        &row.actor_id,
        &row.answer_conversation_id,
        &row.answer_message_id,
        &row.output_envelope_id,
    ] {
        validate_source_id(id).map_err(AgentStoreError::Invalid)?;
    }
    if row.answer_revision != 1 || row.created_at_ms <= 0 || row.expires_at_ms <= row.created_at_ms
    {
        return Err(AgentStoreError::Inaccessible);
    }
    let values: Vec<AgentCitation> =
        serde_json::from_str(&row.citations_json).map_err(|_| AgentStoreError::Inaccessible)?;
    let mut ids = BTreeSet::new();
    if values.iter().any(|value| {
        value.answer_message_id != row.answer_message_id
            || value.answer_revision != 1
            || value.source_revision == 0
            || value.source_revision > i64::MAX as u64
            || value.source_device.is_some()
            || desk_agent_protocol::ai_agent::source_ref::SourceRef::parse(&value.source_id)
                .is_none()
            || !ids.insert(value.source_id.as_str())
    }) {
        return Err(AgentStoreError::Inaccessible);
    }
    Ok(values)
}

pub fn charge(row: &citation::Model) -> Result<i64, AgentStoreError> {
    i64::try_from(
        row.actor_id.len()
            + row.answer_conversation_id.len()
            + row.answer_message_id.len()
            + row.output_envelope_id.len()
            + row.citations_json.len()
            + 6 * 8,
    )
    .map_err(|_| AgentStoreError::Capacity)
}

/// The caller owns the original actor fence, completed the native CAS, and
/// uses a savepoint so optional citation storage cannot discard its answer.
pub async fn write_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    rows: Vec<citation::Model>,
    policy: &AgentDataPolicy,
) -> Result<(), AgentStoreError> {
    let mut bytes = 0_i64;
    for row in &rows {
        validate(row)?;
        if row.actor_id != actor {
            return Err(AgentStoreError::Inaccessible);
        }
        bytes = bytes
            .checked_add(charge(row)?)
            .ok_or(AgentStoreError::Capacity)?;
    }
    if bytes == 0 {
        return Ok(());
    }
    super::projection::adjust_metadata_on(db, actor, bytes, Some(policy.max_metadata_bytes))
        .await?;
    // Only own display metadata is written after its quota phase.
    for row in rows {
        let mut row: citation::ActiveModel = row.into();
        row.id = sea_orm::ActiveValue::NotSet;
        row.insert(db).await?;
    }
    Ok(())
}

/// Owner snapshot supplies the actual page's answer IDs and output envelope IDs.
/// Current source access is resolved on click, never granted by this projection.
pub async fn load_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    conversation: &str,
    answers: &[(String, String)],
    now: u64,
    batch_size: u32,
) -> Result<BTreeMap<String, AnswerCitations>, AgentStoreError> {
    if answers.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut result = BTreeMap::new();
    for answers in answers.chunks(batch_size as usize) {
        let rows = citation::Entity::find()
            .filter(citation::Column::ActorId.eq(actor))
            .filter(citation::Column::AnswerConversationId.eq(conversation))
            .filter(
                citation::Column::AnswerMessageId.is_in(answers.iter().map(|(id, _)| id.clone())),
            )
            .filter(citation::Column::ExpiresAtMs.gt(signed(now)?))
            .limit(answers.len() as u64 + 1)
            .all(db)
            .await?;
        for row in rows {
            let Some((_, envelope)) = answers.iter().find(|(id, _)| *id == row.answer_message_id)
            else {
                return Err(AgentStoreError::Inaccessible);
            };
            if row.output_envelope_id != *envelope {
                continue;
            }
            let Ok(values) = validate(&row) else {
                continue;
            };
            if result
                .insert(
                    row.answer_message_id,
                    AnswerCitations {
                        citations: values,
                        incomplete: row.incomplete,
                    },
                )
                .is_some()
            {
                return Err(AgentStoreError::Inaccessible);
            }
        }
    }
    Ok(result)
}

pub struct CitationGc {
    pub refunded_bytes: i64,
    pub has_more: bool,
    pub invalid: u64,
}

/// No native/source reads follow the caller's final combined quota refund.
/// Rows are immutable; refund only exactly fenced display projections removed here.
pub async fn collect_expired_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
    now: i64,
    maximum: u64,
) -> Result<CitationGc, AgentStoreError> {
    const MAX_SCAN_BATCHES: usize = 4;
    if maximum == 0 {
        return Ok(CitationGc {
            refunded_bytes: 0,
            has_more: false,
            invalid: 0,
        });
    }
    let mut plan = CitationGc {
        refunded_bytes: 0,
        has_more: false,
        invalid: 0,
    };
    let mut after_id = 0_i64;
    let mut reclaimed = 0_u64;
    let mut exhausted = false;
    for _ in 0..MAX_SCAN_BATCHES {
        if reclaimed >= maximum {
            break;
        }
        let mut rows = citation::Entity::find()
            .filter(citation::Column::ActorId.eq(actor))
            .filter(citation::Column::ExpiresAtMs.lte(now))
            .filter(citation::Column::Id.gt(after_id))
            .order_by_asc(citation::Column::Id)
            .limit(maximum.saturating_add(1))
            .all(db)
            .await?;
        let batch_has_more = rows.len() as u64 > maximum;
        rows.truncate(maximum as usize);
        if rows.is_empty() {
            exhausted = true;
            break;
        }
        for row in rows {
            after_id = row.id;
            if validate(&row).is_err() {
                plan.invalid += 1;
                continue;
            }
            let bytes = charge(&row)?;
            let deleted = citation::Entity::delete_many()
                .filter(citation::Column::Id.eq(row.id))
                .filter(citation::Column::ActorId.eq(actor))
                .filter(citation::Column::AnswerConversationId.eq(&row.answer_conversation_id))
                .filter(citation::Column::AnswerMessageId.eq(&row.answer_message_id))
                .filter(citation::Column::AnswerRevision.eq(row.answer_revision))
                .filter(citation::Column::OutputEnvelopeId.eq(&row.output_envelope_id))
                .filter(citation::Column::CitationsJson.eq(&row.citations_json))
                .filter(citation::Column::Incomplete.eq(row.incomplete))
                .filter(citation::Column::CreatedAtMs.eq(row.created_at_ms))
                .filter(citation::Column::ExpiresAtMs.eq(row.expires_at_ms))
                .exec(db)
                .await?;
            if deleted.rows_affected != 1 {
                return Err(AgentStoreError::Inaccessible);
            }
            reclaimed += 1;
            plan.refunded_bytes = plan
                .refunded_bytes
                .checked_add(bytes)
                .ok_or(AgentStoreError::Capacity)?;
            if reclaimed >= maximum {
                break;
            }
        }
        if !batch_has_more {
            exhausted = true;
            break;
        }
    }
    // Corrupt optional metadata remains held and observable without an
    // immediate rescan loop. It never enables a citation or earns a refund.
    plan.has_more = !exhausted && reclaimed > 0;
    Ok(plan)
}
