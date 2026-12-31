//! Personal-agent storage shared by Manager and standalone Signal.
//! Callers own transactions, native authorization, configuration and billing.
//! A stored snapshot establishes content identity, never permission to use it.

pub mod agent_view_clock;
pub mod citations;
pub mod datetime;
pub mod decision_resume;
pub mod delegation_budget;
pub mod delegation_group;
pub mod device_roster;
pub mod entity;
pub mod entity_table;
pub mod evidence;
pub mod history_chunk;
pub mod history_native;
pub mod history_query;
pub mod history_window;
pub mod issue_authority;
pub mod issue_events;
pub mod issue_reply;
pub mod keyword_search;
pub mod main_request;
pub mod memory_control;
pub mod memory_gc;
pub mod memory_history;
pub mod memory_index;
pub mod memory_keyword;
pub mod memory_quota;
pub mod memory_write;
pub mod model_sources;
pub mod output_gc;
pub mod output_store;
pub mod owner_question;
pub mod owner_window;
pub mod projection;
pub mod proposal_review;
pub mod retire_collaboration;
pub mod retrieval_cache;
pub mod schedule;
pub mod secret_store;
pub mod session_projection;
pub mod skill_package;
pub mod skill_store;
pub mod snapshot_input;
pub mod source_lifecycle;
pub mod source_rows;
pub mod subagent_store;
pub mod suppression;
pub mod upload_store;
pub mod workbench;

use entity::agent_quota as quota;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, Set, sea_query::OnConflict,
};

#[derive(Debug)]
pub enum AgentStoreError {
    Inaccessible,
    SourceUnavailable,
    UnobservedMemoryTarget,
    Capacity,
    ReplyBudget(&'static str),
    Invalid(&'static str),
    Stale { current_revision: u64 },
    Backend(DbErr),
}

impl From<DbErr> for AgentStoreError {
    fn from(error: DbErr) -> Self {
        Self::Backend(error)
    }
}

impl AgentStoreError {
    #[inline]
    pub fn into_agent_error(self) -> desk_agent_protocol::AgentError {
        use desk_agent_protocol::AgentErrorKind::{Internal, InvalidInput};
        let (kind, message, retryable, safe_for_model) = match self {
            Self::Inaccessible => (Internal, "agent data is inaccessible", false, false),
            Self::SourceUnavailable => (
                InvalidInput,
                "Requested source is unavailable. Use a source_id returned earlier in this conversation: from memory_read or memory_search for memory_read(target=\"source\"), and from conversation_search for conversation_read.",
                false,
                true,
            ),
            Self::UnobservedMemoryTarget => (
                InvalidInput,
                "Cannot update or forget a memory before reading its current content in this conversation. Call memory_read(target=\"current\") or memory_search first, then retry.",
                false,
                true,
            ),
            Self::Capacity => (
                InvalidInput,
                "Agent data capacity or read budget reached; the requested scope is incomplete",
                false,
                true,
            ),
            Self::ReplyBudget(message) => (InvalidInput, message, false, true),
            Self::Invalid(message) => (Internal, message, false, false),
            Self::Stale { .. } => (
                Internal,
                "agent data changed; synchronize before retrying",
                true,
                false,
            ),
            Self::Backend(_) => (Internal, "agent data storage is unavailable", true, false),
        };
        desk_agent_protocol::AgentError {
            kind,
            message: message.into(),
            retryable,
            safe_for_model,
            error_code: None,
        }
    }
}

/// Only call after the original transaction's final business write.
pub async fn ensure_quota_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
) -> Result<(), AgentStoreError> {
    quota::Entity::insert(quota::ActiveModel {
        actor_id: Set(actor.into()),
        history_records: Set(0),
        history_body_bytes: Set(0),
        memory_records: Set(0),
        memory_body_bytes: Set(0),
        term_records: Set(0),
        metadata_bytes: Set(8192),
        output_gc_next_scan_at_ms: Set(Some(jiff::Timestamp::now().as_millisecond())),
        revision: Set(1),
        ..Default::default()
    })
    .on_conflict(
        OnConflict::column(quota::Column::ActorId)
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;
    Ok(())
}

#[inline]
pub fn increment(value: i64) -> Result<i64, AgentStoreError> {
    value
        .checked_add(1)
        .filter(|v| *v > 0)
        .ok_or(AgentStoreError::Invalid("agent generation exhausted"))
}
#[inline]
pub fn signed(value: u64) -> Result<i64, AgentStoreError> {
    i64::try_from(value).map_err(|_| AgentStoreError::Invalid("agent counter out of range"))
}
#[inline]
pub fn unsigned(value: i64) -> Result<u64, AgentStoreError> {
    u64::try_from(value).map_err(|_| AgentStoreError::Invalid("invalid agent counter state"))
}

pub async fn runtime_on<C: ConnectionTrait>(
    db: &C,
    actor: &str,
) -> Result<entity::agent_runtime::Model, AgentStoreError> {
    entity::agent_runtime::Entity::find()
        .filter(entity::agent_runtime::Column::ActorId.eq(actor))
        .one(db)
        .await?
        .ok_or(AgentStoreError::Invalid("missing agent runtime row"))
}

#[cfg(test)]
mod tests;
