//! Lock-free configuration loading and settings counter helpers.

use super::*;
use crate::config::ConfigConnection;

pub(super) fn valid(row: &settings::Model) -> bool {
    [
        row.event_rows,
        row.compact_rows,
        row.detail_rows,
        row.rollup_rows,
        row.trimmed_details,
        row.dropped_pending_events,
    ]
    .into_iter()
    .all(|value| value >= 0)
}

pub(super) async fn load_configuration<C: sea_orm::ConnectionTrait>(
    conn: &C,
    config_conn: &impl ConfigConnection,
) -> Result<(settings::Model, MetricsSettings), DbErr> {
    let row = settings::Entity::find_by_id(1)
        .one(conn)
        .await?
        .ok_or_else(|| DbErr::Custom("metrics settings unavailable".into()))?;
    if row.schema_version != STORE_SCHEMA_VERSION || !valid(&row) {
        return Err(DbErr::Custom("metrics schema unavailable".into()));
    }
    let config = config_conn.config_read().await.model_metrics.clone();
    config
        .validate()
        .map_err(|_| DbErr::Custom("metrics settings unavailable".into()))?;
    Ok((row, config))
}

pub(super) async fn bounded_row_count<C: sea_orm::ConnectionTrait>(
    conn: &C,
    table: &str,
    limit: i64,
) -> Result<i64, DbErr> {
    if ![
        "model_metric_event",
        "model_metric_compact",
        "model_metric_record",
        "model_metric_rollup",
    ]
    .contains(&table)
    {
        return Err(DbErr::Custom("unsupported metrics table probe".into()));
    }
    let cap = limit.max(1);
    let sql = format!("SELECT COUNT(*) AS cnt FROM (SELECT 1 FROM {table} LIMIT ?) AS t");
    let row = conn
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            sql,
            [cap.into()],
        ))
        .await?
        .ok_or_else(|| DbErr::Custom("metrics bounded count returned no row".into()))?;
    row.try_get::<i64>("", "cnt")
}

pub(super) async fn probe_pressure<C: sea_orm::ConnectionTrait>(
    conn: &C,
    table: &str,
    prev_active: bool,
    budget: u32,
) -> Result<(bool, i64, i64), DbErr> {
    let high = i64::from(budget).saturating_mul(9) / 10;
    let low = desk_diagnose_core::model_observability::capacity::low_water(i64::from(budget));
    let observed = bounded_row_count(conn, table, i64::from(budget).max(high).max(1)).await?;
    if (!prev_active && observed < high) || (prev_active && observed <= low) {
        return Ok((false, observed, 0));
    }
    let trim = observed.saturating_sub(low).max(1);
    Ok((true, observed, trim))
}

pub(super) async fn partial<C: sea_orm::ConnectionTrait>(conn: &C) -> Result<(), DbErr> {
    settings::Entity::update_many()
        .col_expr(settings::Column::CoveragePartial, Expr::value(true))
        .filter(settings::Column::Id.eq(1))
        .filter(settings::Column::CoveragePartial.eq(false))
        .exec(conn)
        .await?;
    Ok(())
}

pub(super) async fn add_trimmed_details<C: sea_orm::ConnectionTrait>(
    conn: &C,
    delta: i64,
) -> Result<(), DbErr> {
    if delta <= 0 {
        return Ok(());
    }
    settings::Entity::update_many()
        .col_expr(
            settings::Column::TrimmedDetails,
            sea_orm::ExprTrait::add(Expr::col(settings::Column::TrimmedDetails), delta),
        )
        .filter(settings::Column::Id.eq(1))
        .exec(conn)
        .await?;
    Ok(())
}

pub(super) async fn add_dropped_pending_events<C: sea_orm::ConnectionTrait>(
    conn: &C,
    delta: i64,
) -> Result<(), DbErr> {
    if delta <= 0 {
        return Ok(());
    }
    settings::Entity::update_many()
        .col_expr(
            settings::Column::DroppedPendingEvents,
            sea_orm::ExprTrait::add(Expr::col(settings::Column::DroppedPendingEvents), delta),
        )
        .col_expr(settings::Column::CoveragePartial, Expr::value(true))
        .filter(settings::Column::Id.eq(1))
        .exec(conn)
        .await?;
    Ok(())
}
