//! A persistent subagent or a single-task skill worker of a main conversation.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_subagent")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "subagent_id")]
    pub subagent_id: String,
    pub actor_id: String,
    pub device_id: String,
    /// The main conversation; in the workbench, the work's execution session.
    #[sea_orm(indexed)]
    pub root_conversation_id: String,
    /// The subagent's own conversation, fixed for its lifetime.
    #[sea_orm(unique_key = "child_conversation_id")]
    pub child_conversation_id: String,
    /// Identifies the creating tool call or workbench dispatch, for replay.
    #[sea_orm(unique_key = "origin_key")]
    pub origin_key: String,
    #[sea_orm(default_value = false)]
    pub ephemeral_fork: bool,
    pub name: String,
    pub instructions: String,
    /// The data label of the creating call or dispatch, which the host's own
    /// notices about this subagent derive from.
    pub creation_label_json: String,
    /// JSON device ids, or absent to follow all of the main conversation's
    /// current devices.
    pub device_refs_json: Option<String>,
    /// Advances each time a mailbox entry starts a new activation; the quota
    /// below belongs to the current activation.
    pub activation: i64,
    pub activation_model_calls: i64,
    pub activation_tool_calls: i64,
    pub model_calls_used: i64,
    pub tool_calls_used: i64,
    /// The last sequence assigned to an ended task.
    pub ended_seq: i64,
    /// The owner's read position among ended tasks, synced across clients.
    pub owner_read_seq: i64,
    #[sea_orm(indexed)]
    pub deleted_at_ms: Option<i64>,
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
