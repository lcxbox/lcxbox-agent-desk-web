//! A short-lived repository archive, scoped to the importing actor.
use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_skill_fetch")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub fetch_id: String,
    pub scope_key: String,
    #[sea_orm(indexed)]
    pub actor_id: String,
    pub repo_ref: String,
    #[sea_orm(indexed)]
    pub expires_at_ms: i64,
    /// Standalone signal stores the bytes beside the database.
    pub archive: Option<Vec<u8>>,
}
impl ActiveModelBehavior for ActiveModel {}
