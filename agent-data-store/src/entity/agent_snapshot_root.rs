//! A durable device operation also acts as the retry queue for its report.
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_snapshot_root")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub operation_id: String,
    #[sea_orm(indexed)]
    pub conversation_id: String,
    pub snapshot_input_seq: i64,
    pub actor_id: String,
    pub device_id: String,
    pub authority: String,
    pub os_user: String,
    pub execution_epoch: i64,
    #[sea_orm(column_type = "Text")]
    pub root_json: String,
    #[sea_orm(column_type = "Text")]
    pub generations_json: String,
    #[sea_orm(indexed)]
    pub state: String,
    pub claim_revision: i64,
    pub next_attempt_ms: i64,
    #[sea_orm(column_type = "Text", nullable)]
    pub report_json: Option<String>,
    pub projected: bool,
}
impl ActiveModelBehavior for ActiveModel {}
