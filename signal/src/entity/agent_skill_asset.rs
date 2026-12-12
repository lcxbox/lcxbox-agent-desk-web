use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_skill_asset")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "skill_asset_version_path")]
    pub skill_id: String,
    #[sea_orm(unique_key = "skill_asset_version_path")]
    pub version: i64,
    #[sea_orm(unique_key = "skill_asset_version_path")]
    pub path: String,
    pub media_type: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub content_key: String,
    pub created_at_ms: i64,
}

impl ActiveModelBehavior for ActiveModel {}
