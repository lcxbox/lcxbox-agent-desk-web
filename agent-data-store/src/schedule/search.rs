//! Owner-scoped filters run before pagination, including pending execution approval.
use super::ScheduleStoreError;
use crate::entity::{agent_schedule as entity, agent_schedule_run as run};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, EntityTrait, ExprTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, sea_query::Query,
};
#[allow(clippy::too_many_arguments)]
pub async fn search<C: ConnectionTrait>(
    db: &C,
    owner: i32,
    after: i64,
    limit: u64,
    kind: Option<&str>,
    status: Option<&str>,
    title: Option<&str>,
    device: Option<&str>,
    conversation: Option<&str>,
    attention: bool,
) -> Result<(Vec<entity::Model>, u64, u64), ScheduleStoreError> {
    if owner <= 0
        || after < 0
        || limit == 0
        || limit > 100
        || title.is_some_and(|value| value.len() > 256 || value.chars().any(char::is_control))
        || conversation.is_some_and(|value| {
            value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
        })
        || device.is_some_and(|value| value.is_empty() || value.len() > 256)
    {
        return Err(ScheduleStoreError::Invalid);
    }
    let mut query = entity::Entity::find()
        .filter(entity::Column::OwnerUserId.eq(owner))
        .filter(entity::Column::Status.ne("deleted"));
    if let Some(kind) = kind {
        query = query.filter(entity::Column::Kind.eq(kind));
    }
    if let Some(status) = status {
        query = query.filter(entity::Column::Status.eq(status));
    }
    if let Some(device) = device {
        query = query.filter(entity::Column::TargetDeviceId.eq(device));
    }
    if let Some(conversation) = conversation {
        query = query.filter(entity::Column::SourceConversationId.eq(conversation));
    }
    if let Some(title) = title.filter(|value| !value.trim().is_empty()) {
        let escaped = title
            .trim()
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        query = query.filter(
            sea_orm::sea_query::Expr::expr(sea_orm::sea_query::Func::lower(
                sea_orm::sea_query::Expr::col(entity::Column::Title),
            ))
            .like(sea_orm::sea_query::LikeExpr::new(pattern).escape('\\')),
        );
    }
    let pending = Condition::any()
        .add(entity::Column::Status.is_in(["pending_review", "paused"]))
        .add(
            entity::Column::ActiveRunId.in_subquery(
                Query::select()
                    .column(run::Column::RunId)
                    .from(run::Entity)
                    .and_where(run::Column::OwnerUserId.eq(owner))
                    .and_where(run::Column::Status.eq("awaiting_permission"))
                    .to_owned(),
            ),
        );
    let attention_count = query.clone().filter(pending.clone()).count(db).await?;
    if attention {
        query = query.filter(pending);
    }
    let total = query.clone().count(db).await?;
    let rows = query
        .filter(entity::Column::Id.gt(after))
        .order_by_asc(entity::Column::Id)
        .limit(limit)
        .all(db)
        .await?;
    Ok((rows, total, attention_count))
}
