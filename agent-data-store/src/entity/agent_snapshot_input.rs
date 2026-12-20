//! Input ownership is independent of the session version and the model turn.
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_snapshot_input")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    #[sea_orm(unique_key = "snapshot_input_trigger")]
    pub conversation_id: String,
    #[sea_orm(primary_key, auto_increment = false)]
    pub snapshot_input_seq: i64,
    #[sea_orm(unique_key = "snapshot_input_trigger")]
    pub trigger_kind: String,
    #[sea_orm(unique_key = "snapshot_input_trigger")]
    pub trigger_id: String,
    pub actor_id: String,
    pub request_id: Option<String>,
    pub input_revision: i64,
    pub lease_token: i64,
    pub state: String,
    pub coverage_incomplete: bool,
    pub net_change: Option<String>,
}

impl ActiveModelBehavior for ActiveModel {}
