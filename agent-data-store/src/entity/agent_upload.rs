//! Staged owner-uploaded conversation text and image files awaiting admission or expiry.
//! Owned by `owner_user_id`; deleted once bound into an admitted message's
//! attachment batch, when a linked queued request cancels/expires, or after 24h.

use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_upload")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    #[sea_orm(indexed)]
    pub owner_user_id: String,
    #[sea_orm(indexed)]
    pub request_id: Option<String>,
    pub file_name: String,
    pub kind: String,
    pub media_type: String,
    pub size_bytes: i64,
    pub line_count: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub content: Vec<u8>,
    #[sea_orm(indexed)]
    pub created_at: i64,
}

impl ActiveModelBehavior for ActiveModel {}
