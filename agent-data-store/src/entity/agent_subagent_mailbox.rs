//! Messages between a main conversation and one of its subagents. Claiming an
//! entry appends it to the receiving conversation in the same transaction.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_subagent_mailbox")]
pub struct Model {
    /// Delivery order within each direction.
    #[sea_orm(primary_key)]
    pub id: i64,
    /// Replay key: the issuing call, or task, revision and direction.
    #[sea_orm(unique_key = "entry_key")]
    pub entry_key: String,
    #[sea_orm(indexed)]
    pub subagent_id: String,
    #[sea_orm(indexed)]
    pub root_conversation_id: String,
    /// `to_subagent` or `to_main`.
    pub direction: String,
    /// `MailboxKind` value.
    pub kind: String,
    pub task_id: Option<String>,
    /// `MailboxPayload` JSON, including the data label of its text.
    pub payload_json: String,
    pub created_at: i64,
    #[sea_orm(indexed)]
    pub consumed_at_ms: Option<i64>,
    pub consumer_turn_id: Option<String>,
    /// Set when a stop that included the subagents discarded the entry.
    pub voided_at_ms: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
