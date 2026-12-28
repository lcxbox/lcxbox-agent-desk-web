//! Bounded retention releases rows in independent short transactions.

use std::time::{Duration, Instant};

use super::*;

use desk_signal_facade::service::model_metrics::projection::cleanup_batch;

const CLEANUP_SLICE_BUDGET: Duration = Duration::from_millis(1_500);

async fn update_table_pressure(
    txn: &DatabaseTransaction,
    flag_col: settings::Column,
    count_col: settings::Column,
    prev_active: bool,
    prev_rows: i64,
    next_active: bool,
    next_rows: i64,
) -> Result<(), DbErr> {
    if next_active == prev_active && next_rows == prev_rows {
        return Ok(());
    }
    settings::Entity::update_many()
        .col_expr(count_col, Expr::value(next_rows))
        .col_expr(flag_col, Expr::value(next_active))
        .filter(settings::Column::Id.eq(1))
        .exec(txn)
        .await?;
    Ok(())
}

impl Store {
    async fn has_cleanup_work(&self, now: i64) -> Result<bool, DbErr> {
        use crate::config::ConfigConnection;
        use sea_orm::QuerySelect;

        let read_db = self.db.read();
        let Some(row) = settings::Entity::find_by_id(1).one(&read_db).await? else {
            return Ok(true);
        };
        if row.schema_version != STORE_SCHEMA_VERSION || !resources::valid(&row) {
            return Ok(true);
        }
        let config = read_db.config_read().await.model_metrics.clone();
        if config.validate().is_err() {
            return Ok(true);
        }
        if row.event_cleanup_active
            || row.compact_cleanup_active
            || row.detail_cleanup_active
            || row.rollup_cleanup_active
        {
            return Ok(true);
        }
        for (table, active, budget) in [
            (
                "model_metric_event",
                row.event_cleanup_active,
                config.event_row_budget,
            ),
            (
                "model_metric_compact",
                row.compact_cleanup_active,
                config.compact_row_budget,
            ),
            (
                "model_metric_record",
                row.detail_cleanup_active,
                config.detail_row_budget,
            ),
            (
                "model_metric_rollup",
                row.rollup_cleanup_active,
                config.rollup_row_budget,
            ),
        ] {
            if resources::probe_pressure(&read_db, table, active, budget)
                .await?
                .0
            {
                return Ok(true);
            }
        }
        let detail_cutoff = now.saturating_sub(i64::from(config.detail_days) * DAY);
        let expired_detail = detail::Entity::find()
            .select_only()
            .column(detail::Column::ObjectId)
            .filter(
                Condition::any()
                    .add(detail::Column::StartedAtMs.lt(detail_cutoff))
                    .add(
                        Condition::all()
                            .add(detail::Column::Kind.eq("unassociated"))
                            .add(detail::Column::ReceivedAtMs.lt(detail_cutoff)),
                    ),
            )
            .limit(1)
            .into_tuple::<String>()
            .one(&read_db)
            .await?
            .is_some();
        if expired_detail {
            return Ok(true);
        }
        let mutable_cutoff = now.saturating_sub(i64::from(config.mutable_days) * DAY);
        let day_cutoff = now.saturating_sub(DAY);
        let expired_event = event::Entity::find()
            .select_only()
            .column(event::Column::Id)
            .filter(
                Condition::any()
                    .add(
                        Condition::all()
                            .add(event::Column::Applied.eq(true))
                            .add(event::Column::AssociationPending.eq(false))
                            .add(event::Column::ReceivedAtMs.lt(day_cutoff)),
                    )
                    .add(
                        Condition::all()
                            .add(event::Column::Applied.eq(false))
                            .add(event::Column::ReceivedAtMs.lt(day_cutoff)),
                    )
                    .add(
                        Condition::all()
                            .add(event::Column::AssociationPending.eq(true))
                            .add(event::Column::ReceivedAtMs.lt(mutable_cutoff)),
                    ),
            )
            .limit(1)
            .into_tuple::<i64>()
            .one(&read_db)
            .await?
            .is_some();
        if expired_event {
            return Ok(true);
        }
        let freeze = row
            .frozen_before_ms
            .max(mutable_cutoff.div_euclid(HOUR) * HOUR);
        if freeze != row.frozen_before_ms {
            return Ok(true);
        }
        let unfrozen_rollup = rollup::Entity::find()
            .select_only()
            .column(rollup::Column::Id)
            .filter(rollup::Column::BucketMs.lt(freeze))
            .filter(rollup::Column::Frozen.eq(false))
            .limit(1)
            .into_tuple::<i64>()
            .one(&read_db)
            .await?
            .is_some();
        if unfrozen_rollup {
            return Ok(true);
        }
        let expired_compact = compact::Entity::find()
            .select_only()
            .column(compact::Column::ObjectId)
            .filter(compact::Column::StartedAtMs.lt(freeze))
            .limit(1)
            .into_tuple::<String>()
            .one(&read_db)
            .await?
            .is_some();
        if expired_compact {
            return Ok(true);
        }
        let five_min_cutoff = now.saturating_sub(i64::from(config.five_minute_days) * DAY);
        let hourly_cutoff = now.saturating_sub(i64::from(config.hourly_days) * DAY);
        let expired_rollup = rollup::Entity::find()
            .select_only()
            .column(rollup::Column::Id)
            .filter(
                Condition::any()
                    .add(
                        Condition::all()
                            .add(rollup::Column::GranularityMs.eq(300_000))
                            .add(rollup::Column::BucketMs.lt(five_min_cutoff)),
                    )
                    .add(
                        Condition::all()
                            .add(rollup::Column::GranularityMs.eq(HOUR))
                            .add(rollup::Column::BucketMs.lt(hourly_cutoff)),
                    ),
            )
            .limit(1)
            .into_tuple::<i64>()
            .one(&read_db)
            .await?
            .is_some();
        if expired_rollup {
            return Ok(true);
        }
        let expired_health = health::Entity::find()
            .select_only()
            .column(health::Column::NodeId)
            .filter(health::Column::ReportedAtMs.lt(now.saturating_sub(7 * DAY)))
            .limit(1)
            .into_tuple::<String>()
            .one(&read_db)
            .await?
            .is_some();
        Ok(expired_health)
    }

    pub async fn cleanup(&self, now: i64) -> Result<(), DbErr> {
        if !self.has_cleanup_work(now).await? {
            return Ok(());
        }
        let deadline = Instant::now() + CLEANUP_SLICE_BUDGET;

        // Short txn 1: details.
        {
            let txn = self.db.begin_named().await?;
            let (row, config) = resources::load_configuration(&txn, &self.db).await?;
            let (mut active, _, mut remaining) = resources::probe_pressure(
                &txn,
                "model_metric_record",
                row.detail_cleanup_active,
                config.detail_row_budget,
            )
            .await?;
            let was_active = active;
            let cutoff = now.saturating_sub(i64::from(config.detail_days) * DAY);
            let mut total_removed = 0i64;
            while Instant::now() < deadline {
                let mut selection = detail::Entity::find();
                if !active {
                    selection = selection.filter(
                        Condition::any()
                            .add(detail::Column::StartedAtMs.lt(cutoff))
                            .add(
                                Condition::all()
                                    .add(detail::Column::Kind.eq("unassociated"))
                                    .add(detail::Column::ReceivedAtMs.lt(cutoff)),
                            ),
                    );
                }
                let limit = if active {
                    u64::try_from(remaining.max(1))
                        .unwrap_or(CLEANUP_BATCH_ROWS)
                        .min(CLEANUP_BATCH_ROWS)
                } else {
                    CLEANUP_BATCH_ROWS
                };
                let details = selection
                    .order_by_asc(detail::Column::RetentionPriority)
                    .order_by_asc(detail::Column::StartedAtMs)
                    .order_by_asc(detail::Column::ObjectId)
                    .limit(limit)
                    .all(&txn)
                    .await?;
                if details.is_empty() {
                    break;
                }
                let ids: Vec<_> = details.iter().map(|r| r.object_id.clone()).collect();
                compact::Entity::update_many()
                    .col_expr(compact::Column::DetailTrimmed, Expr::value(true))
                    .filter(compact::Column::ObjectId.is_in(ids.clone()))
                    .exec(&txn)
                    .await?;
                let removed = detail::Entity::delete_many()
                    .filter(detail::Column::ObjectId.is_in(ids))
                    .exec(&txn)
                    .await?;
                let deleted = i64::try_from(removed.rows_affected).unwrap_or(0);
                total_removed = total_removed.saturating_add(deleted);
                if active {
                    remaining = remaining.saturating_sub(deleted);
                    if remaining <= 0 {
                        if Instant::now() < deadline {
                            let (next_active, _, next_remaining) = resources::probe_pressure(
                                &txn,
                                "model_metric_record",
                                true,
                                config.detail_row_budget,
                            )
                            .await?;
                            active = next_active;
                            remaining = next_remaining;
                            if !active {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                if deleted < limit as i64 {
                    break;
                }
            }
            if total_removed > 0 {
                resources::add_trimmed_details(&txn, total_removed).await?;
            }
            let (final_active, final_rows, _) = resources::probe_pressure(
                &txn,
                "model_metric_record",
                was_active,
                config.detail_row_budget,
            )
            .await?;
            update_table_pressure(
                &txn,
                settings::Column::DetailCleanupActive,
                settings::Column::DetailRows,
                row.detail_cleanup_active,
                row.detail_rows,
                final_active,
                final_rows,
            )
            .await?;
            txn.commit().await?;
        }

        // Short txn 2: events.
        if Instant::now() < deadline {
            let txn = self.db.begin_named().await?;
            let (row, config) = resources::load_configuration(&txn, &self.db).await?;
            let (mut active, _, mut remaining) = resources::probe_pressure(
                &txn,
                "model_metric_event",
                row.event_cleanup_active,
                config.event_row_budget,
            )
            .await?;
            let was_active = active;
            while Instant::now() < deadline {
                let mut selection = event::Entity::find()
                    .filter(event::Column::Applied.eq(true))
                    .filter(event::Column::AssociationPending.eq(false));
                if !active {
                    selection =
                        selection.filter(event::Column::ReceivedAtMs.lt(now.saturating_sub(DAY)));
                }
                let limit = if active {
                    u64::try_from(remaining.max(1))
                        .unwrap_or(CLEANUP_BATCH_ROWS)
                        .min(CLEANUP_BATCH_ROWS)
                } else {
                    CLEANUP_BATCH_ROWS
                };
                let applied = selection
                    .order_by_asc(event::Column::Id)
                    .limit(limit)
                    .all(&txn)
                    .await?;
                if applied.is_empty() {
                    break;
                }
                let deleted = remove_events(&txn, &applied).await?;
                if active {
                    remaining = remaining.saturating_sub(deleted);
                    if remaining <= 0 {
                        if Instant::now() < deadline {
                            let (next_active, _, next_remaining) = resources::probe_pressure(
                                &txn,
                                "model_metric_event",
                                true,
                                config.event_row_budget,
                            )
                            .await?;
                            active = next_active;
                            remaining = next_remaining;
                            if !active {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                if deleted < limit as i64 {
                    break;
                }
            }
            let mut dropped_pending = 0i64;
            while Instant::now() < deadline {
                let eligible =
                    if active {
                        Condition::all()
                            .add(
                                Condition::any()
                                    .add(event::Column::Applied.eq(false))
                                    .add(event::Column::AssociationPending.eq(true)),
                            )
                            .add(event::Column::ReceivedAtMs.lt(now.saturating_sub(30_000)))
                    } else {
                        Condition::any()
                            .add(
                                Condition::all()
                                    .add(event::Column::Applied.eq(false))
                                    .add(event::Column::ReceivedAtMs.lt(now.saturating_sub(DAY))),
                            )
                            .add(
                                Condition::all()
                                    .add(event::Column::AssociationPending.eq(true))
                                    .add(event::Column::ReceivedAtMs.lt(
                                        now.saturating_sub(i64::from(config.mutable_days) * DAY),
                                    )),
                            )
                    };
                let limit = if active {
                    u64::try_from(remaining.max(1))
                        .unwrap_or(CLEANUP_BATCH_ROWS)
                        .min(CLEANUP_BATCH_ROWS)
                } else {
                    CLEANUP_BATCH_ROWS
                };
                let pending = event::Entity::find()
                    .filter(eligible)
                    .order_by_asc(event::Column::Id)
                    .limit(limit)
                    .all(&txn)
                    .await?;
                if pending.is_empty() {
                    break;
                }
                for fact in pending.iter().filter(|fact| fact.association_pending) {
                    let state = if fact.received_at_ms
                        < now.saturating_sub(i64::from(config.mutable_days) * DAY)
                    {
                        AssociationGapState::OutsideWindow
                    } else {
                        AssociationGapState::Unavailable
                    };
                    self.end_unassociated(&txn, fact, now, state).await?;
                }
                let deleted = remove_events(&txn, &pending).await?;
                dropped_pending = dropped_pending.saturating_add(deleted);
                if active {
                    remaining = remaining.saturating_sub(deleted);
                    if remaining <= 0 {
                        if Instant::now() < deadline {
                            let (next_active, _, next_remaining) = resources::probe_pressure(
                                &txn,
                                "model_metric_event",
                                true,
                                config.event_row_budget,
                            )
                            .await?;
                            active = next_active;
                            remaining = next_remaining;
                            if !active {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                if deleted < limit as i64 {
                    break;
                }
            }
            if dropped_pending > 0 {
                resources::add_dropped_pending_events(&txn, dropped_pending).await?;
            }
            let (final_active, final_rows, _) = resources::probe_pressure(
                &txn,
                "model_metric_event",
                was_active,
                config.event_row_budget,
            )
            .await?;
            update_table_pressure(
                &txn,
                settings::Column::EventCleanupActive,
                settings::Column::EventRows,
                row.event_cleanup_active,
                row.event_rows,
                final_active,
                final_rows,
            )
            .await?;
            txn.commit().await?;
        }

        // Short txn 3: advance freeze boundary and mark rollups frozen.
        let freeze = if Instant::now() < deadline {
            let txn = self.db.begin_named().await?;
            let (row, config) = resources::load_configuration(&txn, &self.db).await?;
            let (compact_active, compact_rows, _) = resources::probe_pressure(
                &txn,
                "model_metric_compact",
                row.compact_cleanup_active,
                config.compact_row_budget,
            )
            .await?;
            let mut freeze = row.frozen_before_ms.max(
                now.saturating_sub(i64::from(config.mutable_days) * DAY)
                    .div_euclid(HOUR)
                    * HOUR,
            );
            if compact_active {
                let oldest = compact::Entity::find()
                    .order_by_asc(compact::Column::StartedAtMs)
                    .order_by_asc(compact::Column::ObjectId)
                    .limit(cleanup_batch(compact_rows, config.compact_row_budget))
                    .all(&txn)
                    .await?;
                if let Some(last) = oldest.last() {
                    freeze = freeze.max(
                        last.started_at_ms
                            .div_euclid(HOUR)
                            .saturating_add(1)
                            .saturating_mul(HOUR),
                    );
                }
            }
            let next_partial = row.coverage_partial || compact_active;
            if freeze != row.frozen_before_ms || next_partial != row.coverage_partial {
                settings::Entity::update_many()
                    .col_expr(settings::Column::FrozenBeforeMs, Expr::value(freeze))
                    .col_expr(settings::Column::CoveragePartial, Expr::value(next_partial))
                    .filter(settings::Column::Id.eq(1))
                    .exec(&txn)
                    .await?;
            }
            let unfrozen = rollup::Entity::find()
                .filter(rollup::Column::BucketMs.lt(freeze))
                .filter(rollup::Column::Frozen.eq(false))
                .order_by_asc(rollup::Column::BucketMs)
                .order_by_asc(rollup::Column::Id)
                .limit(CLEANUP_BATCH_ROWS)
                .all(&txn)
                .await?;
            if !unfrozen.is_empty() {
                rollup::Entity::update_many()
                    .col_expr(rollup::Column::Frozen, Expr::value(true))
                    .filter(rollup::Column::Id.is_in(unfrozen.into_iter().map(|r| r.id)))
                    .exec(&txn)
                    .await?;
            }
            update_table_pressure(
                &txn,
                settings::Column::CompactCleanupActive,
                settings::Column::CompactRows,
                row.compact_cleanup_active,
                row.compact_rows,
                compact_active,
                compact_rows,
            )
            .await?;
            txn.commit().await?;
            freeze
        } else {
            return Ok(());
        };

        // Short txn 4: delete frozen compact rows.
        if Instant::now() < deadline {
            let txn = self.db.begin_named().await?;
            let (row, config) = resources::load_configuration(&txn, &self.db).await?;
            let effective_freeze = freeze.max(row.frozen_before_ms);
            while Instant::now() < deadline {
                let compact_rows = compact::Entity::find()
                    .filter(compact::Column::StartedAtMs.lt(effective_freeze))
                    .order_by_asc(compact::Column::StartedAtMs)
                    .order_by_asc(compact::Column::ObjectId)
                    .limit(CLEANUP_BATCH_ROWS)
                    .all(&txn)
                    .await?;
                if compact_rows.is_empty() {
                    break;
                }
                let ids: Vec<_> = compact_rows.iter().map(|r| r.object_id.clone()).collect();
                let removed = compact::Entity::delete_many()
                    .filter(compact::Column::ObjectId.is_in(ids))
                    .exec(&txn)
                    .await?;
                if removed.rows_affected < CLEANUP_BATCH_ROWS {
                    break;
                }
            }
            let (final_active, final_rows, _) = resources::probe_pressure(
                &txn,
                "model_metric_compact",
                row.compact_cleanup_active,
                config.compact_row_budget,
            )
            .await?;
            update_table_pressure(
                &txn,
                settings::Column::CompactCleanupActive,
                settings::Column::CompactRows,
                row.compact_cleanup_active,
                row.compact_rows,
                final_active,
                final_rows,
            )
            .await?;
            txn.commit().await?;
        }

        // Short txn 5: rollups.
        while Instant::now() < deadline {
            let txn = self.db.begin_named().await?;
            let (row, config) = resources::load_configuration(&txn, &self.db).await?;
            let (active, observed, remaining) = resources::probe_pressure(
                &txn,
                "model_metric_rollup",
                row.rollup_cleanup_active,
                config.rollup_row_budget,
            )
            .await?;
            let mut selection = rollup::Entity::find();
            if !active {
                selection =
                    selection.filter(
                        Condition::any()
                            .add(
                                Condition::all()
                                    .add(rollup::Column::GranularityMs.eq(300_000))
                                    .add(rollup::Column::BucketMs.lt(
                                        now.saturating_sub(
                                            i64::from(config.five_minute_days) * DAY,
                                        ),
                                    )),
                            )
                            .add(
                                Condition::all()
                                    .add(rollup::Column::GranularityMs.eq(HOUR))
                                    .add(rollup::Column::BucketMs.lt(
                                        now.saturating_sub(i64::from(config.hourly_days) * DAY),
                                    )),
                            ),
                    );
            }
            let limit = if active {
                u64::try_from(remaining.max(1))
                    .unwrap_or(CLEANUP_BATCH_ROWS)
                    .min(CLEANUP_BATCH_ROWS)
            } else {
                CLEANUP_BATCH_ROWS
            };
            let rollups = selection
                .order_by_asc(rollup::Column::BucketMs)
                .order_by_asc(rollup::Column::Id)
                .limit(limit)
                .all(&txn)
                .await?;
            let deleted = if !rollups.is_empty() {
                if active {
                    let boundary = rollups
                        .last()
                        .unwrap()
                        .bucket_ms
                        .div_euclid(HOUR)
                        .saturating_add(1)
                        .saturating_mul(HOUR);
                    settings::Entity::update_many()
                        .col_expr(
                            settings::Column::RollupTrimBeforeMs,
                            Expr::value(row.rollup_trim_before_ms.max(boundary)),
                        )
                        .col_expr(
                            settings::Column::FrozenBeforeMs,
                            Expr::value(row.frozen_before_ms.max(boundary)),
                        )
                        .col_expr(settings::Column::CoveragePartial, Expr::value(true))
                        .filter(settings::Column::Id.eq(1))
                        .exec(&txn)
                        .await?;
                }
                let removed = rollup::Entity::delete_many()
                    .filter(rollup::Column::Id.is_in(rollups.into_iter().map(|r| r.id)))
                    .exec(&txn)
                    .await?;
                i64::try_from(removed.rows_affected).unwrap_or(0)
            } else {
                0
            };
            let (final_active, final_rows, _) = resources::probe_pressure(
                &txn,
                "model_metric_rollup",
                active,
                config.rollup_row_budget,
            )
            .await?;
            let next_rows = if deleted > 0 { final_rows } else { observed };
            update_table_pressure(
                &txn,
                settings::Column::RollupCleanupActive,
                settings::Column::RollupRows,
                row.rollup_cleanup_active,
                row.rollup_rows,
                final_active,
                next_rows,
            )
            .await?;
            txn.commit().await?;
            if deleted == 0 || (!final_active && deleted < limit as i64) {
                break;
            }
        }

        // Short txn 6: stale health rows.
        if Instant::now() < deadline {
            let txn = self.db.begin_named().await?;
            let old_nodes = health::Entity::find()
                .filter(health::Column::ReportedAtMs.lt(now.saturating_sub(7 * DAY)))
                .order_by_asc(health::Column::ReportedAtMs)
                .limit(CLEANUP_BATCH_ROWS)
                .all(&txn)
                .await?;
            if !old_nodes.is_empty() {
                health::Entity::delete_many()
                    .filter(health::Column::NodeId.is_in(old_nodes.into_iter().map(|r| r.node_id)))
                    .exec(&txn)
                    .await?;
            }
            txn.commit().await?;
        }
        Ok(())
    }
}

async fn remove_events(txn: &DatabaseTransaction, rows: &[event::Model]) -> Result<i64, DbErr> {
    if rows.is_empty() {
        return Ok(0);
    }
    let removed = event::Entity::delete_many()
        .filter(event::Column::Id.is_in(rows.iter().map(|r| r.id)))
        .exec(txn)
        .await?;
    Ok(i64::try_from(removed.rows_affected).unwrap_or(0))
}
