use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

/// Durable multi-turn agent session for the single-node OSS signal runtime.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_session")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique)]
    pub conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    /// Indexed execution format; unclassified records remain manageable.
    #[sea_orm(indexed)]
    pub conversation_schema_version: Option<i32>,
    /// Optional presentation metadata, independent of the execution snapshot.
    pub title: Option<String>,
    /// Projected normalized prefix of the first non-control user message.
    pub first_question: Option<String>,
    /// Client-assigned continuation identifier mirrored from `state_json`.
    pub client_conversation_id: Option<String>,
    /// Projected session surface (`"ai_agent"` or `"unknown"`).
    #[sea_orm(default_value = "unknown")]
    pub surface: String,
    /// Projected role flags for listing filters (`workbench` roots have both true).
    #[sea_orm(default_value = false)]
    pub is_main: bool,
    #[sea_orm(default_value = false)]
    pub is_workbench: bool,
    /// Projected turn state (`idle` / `running` / `awaiting_approval` / `cancelled` / `failed`).
    #[sea_orm(default_value = "idle")]
    pub turn_state: String,
    /// Projected pause and approval flags for owner attention/approval scans.
    #[sea_orm(default_value = false)]
    pub has_decision_pause: bool,
    #[sea_orm(default_value = false)]
    pub has_terminal_permission_wait: bool,
    #[sea_orm(default_value = false)]
    pub has_open_question: bool,
    /// Public device ref a subagent is waiting for, if any (never a raw numeric id).
    pub waiting_device_ref: Option<String>,
    #[sea_orm(default_value = 0)]
    pub pending_approval_count: i32,
    #[sea_orm(default_value = 0)]
    pub input_revision: i64,
    #[sea_orm(default_value = 0)]
    pub message_count: i32,
    pub state_json: String,
    /// Owner approval preference, versioned independently from the turn CAS.
    pub approval_preference_json: Option<String>,
    pub version: i64,
    pub lease_token: i64,
    pub lease_deadline: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
