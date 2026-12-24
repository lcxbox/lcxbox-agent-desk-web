//! Append-only cold history chunks for `agent_session`.
//!
//! Composite unique index `uq_agent_session_history_chunk_conv_seq(conversation_id, chunk_seq)`
//! and cleanup index `idx_agent_session_history_chunk_actor_conv(actor_id, conversation_id)`
//! are created by each host's DDL so both SQLite and PostgreSQL stay identical.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_session_history_chunk")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub conversation_id: String,
    pub actor_id: String,
    pub chunk_seq: i32,
    pub start_index: i32,
    pub message_count: i32,
    pub first_message_id: String,
    pub last_message_id: String,
    #[sea_orm(column_type = "Text")]
    pub chunk_json: String,
    pub created_at_ms: i64,
}

impl ActiveModelBehavior for ActiveModel {}
