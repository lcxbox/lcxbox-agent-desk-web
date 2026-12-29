//! A task the main agent assigned to a subagent. The subagent records its
//! state and result; the host does not verify completion.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_subagent_task")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "task_id")]
    pub task_id: String,
    #[sea_orm(indexed)]
    pub subagent_id: String,
    #[sea_orm(indexed)]
    pub root_conversation_id: String,
    /// The main conversation's delegation group when the task was assigned:
    /// its goal segment, scheduled run or owner input.
    #[sea_orm(indexed)]
    pub group_id: String,
    #[sea_orm(unique_key = "origin_key")]
    pub origin_key: String,
    pub title: String,
    pub details: String,
    pub acceptance_criteria_json: String,
    /// `SubAgentTaskState` value.
    #[sea_orm(indexed)]
    pub state: String,
    /// `SubAgentTaskResult` JSON.
    pub result_json: Option<String>,
    pub revision: i64,
    /// Assigned under the child lock when the task ends.
    pub ended_seq: Option<i64>,
    /// Set once the owner displays this ended task.
    pub owner_read_at_ms: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
