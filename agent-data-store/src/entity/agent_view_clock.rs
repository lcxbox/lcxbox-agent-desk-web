//! Presentation-only monotonic view clock for an agent conversation.
//!
//! Bumped as the final leaf write of top-level transactions that change
//! projected child tables without incrementing `agent_session.version`.
//! When a session is deleted and may later be recreated with the same
//! `conversation_id`, `generation` advances and the deleted `version` is
//! folded into `seq` so the new session never reuses an older view revision.

use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_view_clock")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub conversation_id: String,
    #[sea_orm(default_value = 1)]
    pub generation: i64,
    #[sea_orm(default_value = 0)]
    pub seq: i64,
    #[sea_orm(default_value = 0)]
    pub safety_retraction_revision: i64,
}

impl ActiveModelBehavior for ActiveModel {}
