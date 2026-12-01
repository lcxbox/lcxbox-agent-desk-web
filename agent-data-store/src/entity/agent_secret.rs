//! Owner-entered secrets, encrypted at rest. A row is written unbound when an
//! owner input is converted and bound to the conversation that admits the
//! input. Deleting a secret clears its value and keeps the row, so a resent
//! input never revives it; the row goes with its conversation.

use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "agent_secret")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(unique_key = "secret_ref")]
    pub secret_ref: String,
    #[sea_orm(indexed)]
    pub owner_user_id: String,
    pub kind: String,
    /// The queued owner request that carries the input, set when it queues.
    #[sea_orm(indexed)]
    pub request_id: Option<String>,
    /// The conversation whose turns may use the secret; empty until bound.
    #[sea_orm(indexed)]
    pub scope_id: Option<String>,
    /// The root conversation or workbench whose deletion removes the row.
    #[sea_orm(indexed)]
    pub container_id: Option<String>,
    /// The conversation and message where the owner entered the secret.
    pub source_conversation_id: Option<String>,
    pub source_message_id: Option<String>,
    pub nonce: Option<Vec<u8>>,
    pub ciphertext: Option<Vec<u8>>,
    pub deleted: bool,
    /// Unix milliseconds.
    #[sea_orm(indexed)]
    pub created_at: i64,
    /// Unix milliseconds.
    pub bound_at: Option<i64>,
}

impl ActiveModelBehavior for ActiveModel {}
