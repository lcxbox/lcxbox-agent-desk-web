//! Stable owner-only window ordering. Hosts reauthorize each row on every page.
use crate::{AgentStoreError, entity::agent_history as history};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use desk_agent_protocol::ai_agent::{
    history_window::{AgentHistoryWindowRequest, AgentHistoryWindowView},
    source::SourceAvailability,
};
use sea_orm::{
    ColumnTrait, EntityTrait, ExprTrait, QueryFilter,
    sea_query::{Condition, Expr},
};
use serde::{Deserialize, Serialize};

pub const LIMIT: u64 = 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub source_id: String,
    pub revision: u64,
    pub view: AgentHistoryWindowView,
    pub anchor: String,
    pub tail: String,
    pub tail_revision: i64,
    pub boundary: String,
    pub forward: bool,
}
impl Cursor {
    pub fn decode(request: &AgentHistoryWindowRequest) -> Result<Option<Self>, AgentStoreError> {
        request
            .cursor
            .as_ref()
            .map(|raw| {
                let bytes = URL_SAFE_NO_PAD
                    .decode(
                        raw.strip_prefix("rh1_")
                            .ok_or(AgentStoreError::Inaccessible)?,
                    )
                    .map_err(|_| AgentStoreError::Inaccessible)?;
                serde_json::from_slice(&bytes).map_err(|_| AgentStoreError::Inaccessible)
            })
            .transpose()
    }

    pub fn encode(&self) -> Result<String, AgentStoreError> {
        let bytes = serde_json::to_vec(self).map_err(|_| AgentStoreError::Inaccessible)?;
        let value = format!("rh1_{}", URL_SAFE_NO_PAD.encode(bytes));
        if value.len() > 2048 {
            return Err(AgentStoreError::Capacity);
        }
        Ok(value)
    }
}
pub fn available(value: &desk_agent_protocol::ai_agent::source::AgentSourceResolution) -> bool {
    matches!(
        value.availability,
        SourceAvailability::Available | SourceAvailability::Partial | SourceAvailability::Redacted
    ) && value.content.is_some()
        && value.locator.is_some()
}
pub fn position(row: &history::Model) -> (i64, i32, i64) {
    (row.admitted_generation, row.fragment_index, row.id)
}
pub fn bound(row: &history::Model, forward: bool, inclusive: bool) -> Condition {
    let generation = Expr::col(history::Column::AdmittedGeneration);
    let fragment = Expr::col(history::Column::FragmentIndex);
    let source = Expr::col(history::Column::Id);
    let mut result = Condition::any()
        .add(if forward {
            generation.clone().gt(row.admitted_generation)
        } else {
            generation.clone().lt(row.admitted_generation)
        })
        .add(
            Condition::all()
                .add(generation.clone().eq(row.admitted_generation))
                .add(if forward {
                    fragment.clone().gt(row.fragment_index)
                } else {
                    fragment.clone().lt(row.fragment_index)
                }),
        )
        .add(
            Condition::all()
                .add(generation.clone().eq(row.admitted_generation))
                .add(fragment.clone().eq(row.fragment_index))
                .add(if forward {
                    source.clone().gt(row.id)
                } else {
                    source.clone().lt(row.id)
                }),
        );
    if inclusive {
        result = result.add(
            Condition::all()
                .add(generation.eq(row.admitted_generation))
                .add(fragment.eq(row.fragment_index))
                .add(source.eq(row.id)),
        );
    }
    result
}
pub fn base(actor: &str, anchor: &history::Model) -> sea_orm::Select<history::Entity> {
    history::Entity::find()
        .filter(history::Column::ActorId.eq(actor))
        .filter(history::Column::ConversationId.eq(&anchor.conversation_id))
        .filter(history::Column::RootConversationId.eq(&anchor.root_conversation_id))
        .filter(history::Column::DeviceRef.eq(&anchor.device_ref))
        .filter(history::Column::DeletedAtMs.is_null())
}
