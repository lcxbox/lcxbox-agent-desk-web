use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "agent_grant_reservation")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique)]
    pub reservation_id: String,
    /// Stable consumption group id: equals `reservation_id` when this row
    /// actually consumed a grant use, or inherits the consuming origin's id
    /// when reusing the same source. Directory reads have neither id.
    pub origin_reservation_id: Option<String>,
    #[sea_orm(indexed)]
    pub grant_id: Option<String>,
    pub run_id: String,
    #[sea_orm(unique)]
    pub call_id: String,
    #[sea_orm(unique)]
    pub work_id: i64,
    pub canonical_input_digest_sha256: String,
    pub state: String,
    pub generation: i64,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
