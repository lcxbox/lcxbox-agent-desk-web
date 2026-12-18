//! Single-node TURN usage collection helpers (collect-only, no billing).
//!
//! The portable/signal server folds per-connection TURN byte counters into a
//! per-device hourly rollup stored in the local sqlite database. Connections
//! that cannot be resolved to a device fall back to the raw `connection_id`.

use crate::config::connection::DatabaseConnection;
#[cfg(test)]
use desk_agent_data_store::entity_table::EntityTableExt;
use std::collections::HashMap;

use sea_orm::prelude::DateTime as NaiveDateTime;
use sea_orm::prelude::DateTimeUtc;
use sea_orm::prelude::Expr;
use sea_orm::sea_query::{ExprTrait, OnConflict};
use sea_orm::{ActiveValue::Set, DbErr, EntityTrait, FromQueryResult};
use tokio::sync::RwLock;

use crate::entity::turn_usage;
use crate::usage_query::{Granularity, time_bucket_expr};

/// In-process map from signaling `connection_id` to its resolved `device_code`,
/// populated while a connection is live. The portable server is a single
/// process, so this is purely node-local state with no cross-instance concerns.
pub type ConnectionDeviceMap = RwLock<HashMap<String, String>>;

/// A signed increment to apply to one `(device_code, hour_bucket)` rollup row.
/// Traffic is split into the billable `relay_*` dimension (ChannelData + Send/Data
/// indications) and the observation-only `control_*` dimension (STUN + TURN control).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnUsageDelta {
    pub relay_received_bytes: i64,
    pub relay_sent_bytes: i64,
    pub relay_received_pkts: i64,
    pub relay_sent_pkts: i64,
    pub control_received_bytes: i64,
    pub control_sent_bytes: i64,
    pub control_received_pkts: i64,
    pub control_sent_pkts: i64,
}

impl TurnUsageDelta {
    /// Whether this delta carries any traffic (used to skip no-op upserts).
    pub fn is_zero(&self) -> bool {
        self.relay_received_bytes == 0
            && self.relay_sent_bytes == 0
            && self.relay_received_pkts == 0
            && self.relay_sent_pkts == 0
            && self.control_received_bytes == 0
            && self.control_sent_bytes == 0
            && self.control_received_pkts == 0
            && self.control_sent_pkts == 0
    }
}

/// Truncate a timestamp to the start of its UTC hour.
pub fn truncate_to_hour(ts: DateTimeUtc) -> DateTimeUtc {
    desk_agent_data_store::datetime::hour_bucket(ts)
}

/// Atomically add `delta` to the `(device_code, hour_bucket)` rollup, inserting
/// the row when absent. The `ON CONFLICT DO UPDATE` adds the delta to the
/// existing counters, so repeated flushes accumulate.
pub async fn upsert_turn_usage(
    db: &DatabaseConnection,
    device_code: &str,
    hour_bucket: DateTimeUtc,
    delta: &TurnUsageDelta,
) -> Result<(), DbErr> {
    let now = desk_agent_data_store::datetime::utc_now();
    let model = turn_usage::ActiveModel {
        device_code: Set(device_code.to_string()),
        hour_bucket: Set(hour_bucket),
        relay_received_bytes: Set(delta.relay_received_bytes),
        relay_sent_bytes: Set(delta.relay_sent_bytes),
        relay_received_pkts: Set(delta.relay_received_pkts),
        relay_sent_pkts: Set(delta.relay_sent_pkts),
        control_received_bytes: Set(delta.control_received_bytes),
        control_sent_bytes: Set(delta.control_sent_bytes),
        control_received_pkts: Set(delta.control_received_pkts),
        control_sent_pkts: Set(delta.control_sent_pkts),
        updated_at: Set(now),
    };

    turn_usage::Entity::insert(model)
        .on_conflict(
            OnConflict::columns([
                turn_usage::Column::DeviceCode,
                turn_usage::Column::HourBucket,
            ])
            // Unqualified columns in DO UPDATE reference the existing row, so
            // these expressions accumulate the delta into the stored counters.
            .value(
                turn_usage::Column::RelayReceivedBytes,
                Expr::col(turn_usage::Column::RelayReceivedBytes).add(delta.relay_received_bytes),
            )
            .value(
                turn_usage::Column::RelaySentBytes,
                Expr::col(turn_usage::Column::RelaySentBytes).add(delta.relay_sent_bytes),
            )
            .value(
                turn_usage::Column::RelayReceivedPkts,
                Expr::col(turn_usage::Column::RelayReceivedPkts).add(delta.relay_received_pkts),
            )
            .value(
                turn_usage::Column::RelaySentPkts,
                Expr::col(turn_usage::Column::RelaySentPkts).add(delta.relay_sent_pkts),
            )
            .value(
                turn_usage::Column::ControlReceivedBytes,
                Expr::col(turn_usage::Column::ControlReceivedBytes)
                    .add(delta.control_received_bytes),
            )
            .value(
                turn_usage::Column::ControlSentBytes,
                Expr::col(turn_usage::Column::ControlSentBytes).add(delta.control_sent_bytes),
            )
            .value(
                turn_usage::Column::ControlReceivedPkts,
                Expr::col(turn_usage::Column::ControlReceivedPkts).add(delta.control_received_pkts),
            )
            .value(
                turn_usage::Column::ControlSentPkts,
                Expr::col(turn_usage::Column::ControlSentPkts).add(delta.control_sent_pkts),
            )
            .value(turn_usage::Column::UpdatedAt, now)
            .to_owned(),
        )
        .exec(db)
        .await?;
    Ok(())
}

/// One aggregated per-device usage bucket. The time bucket decodes to a tz-less
/// `NaiveDateTime` (UTC), summed over the hours it spans for a `day` query.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct TurnUsageBucket {
    pub device_code: String,
    pub hour_bucket: NaiveDateTime,
    pub relay_received_bytes: i64,
    pub relay_sent_bytes: i64,
    pub relay_received_pkts: i64,
    pub relay_sent_pkts: i64,
    pub control_received_bytes: i64,
    pub control_sent_bytes: i64,
    pub control_received_pkts: i64,
    pub control_sent_pkts: i64,
}

/// Query per-device rollups whose `hour_bucket` falls in `[from, to)`, aggregated to
/// the requested granularity (hour is identity; day folds hours into the UTC day),
/// ordered by bucket then device.
pub async fn query_turn_usage<C: sea_orm::ConnectionTrait>(
    db: &C,
    from: DateTimeUtc,
    to: DateTimeUtc,
    granularity: Granularity,
) -> Result<Vec<TurnUsageBucket>, DbErr> {
    use sea_orm::{ColumnTrait, Order, QueryFilter, QueryOrder, QuerySelect};

    let bucket = time_bucket_expr(granularity);
    turn_usage::Entity::find()
        .select_only()
        .column(turn_usage::Column::DeviceCode)
        .column_as(bucket.clone(), "hour_bucket")
        .column_as(
            Expr::col(turn_usage::Column::RelayReceivedBytes)
                .sum()
                .cast_as("BIGINT"),
            "relay_received_bytes",
        )
        .column_as(
            Expr::col(turn_usage::Column::RelaySentBytes)
                .sum()
                .cast_as("BIGINT"),
            "relay_sent_bytes",
        )
        .column_as(
            Expr::col(turn_usage::Column::RelayReceivedPkts)
                .sum()
                .cast_as("BIGINT"),
            "relay_received_pkts",
        )
        .column_as(
            Expr::col(turn_usage::Column::RelaySentPkts)
                .sum()
                .cast_as("BIGINT"),
            "relay_sent_pkts",
        )
        .column_as(
            Expr::col(turn_usage::Column::ControlReceivedBytes)
                .sum()
                .cast_as("BIGINT"),
            "control_received_bytes",
        )
        .column_as(
            Expr::col(turn_usage::Column::ControlSentBytes)
                .sum()
                .cast_as("BIGINT"),
            "control_sent_bytes",
        )
        .column_as(
            Expr::col(turn_usage::Column::ControlReceivedPkts)
                .sum()
                .cast_as("BIGINT"),
            "control_received_pkts",
        )
        .column_as(
            Expr::col(turn_usage::Column::ControlSentPkts)
                .sum()
                .cast_as("BIGINT"),
            "control_sent_pkts",
        )
        .filter(turn_usage::Column::HourBucket.gte(from))
        .filter(turn_usage::Column::HourBucket.lt(to))
        .group_by(turn_usage::Column::DeviceCode)
        .group_by(bucket.clone())
        .order_by(bucket, Order::Asc)
        .order_by_asc(turn_usage::Column::DeviceCode)
        .into_model::<TurnUsageBucket>()
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, Schema};

    async fn memory_db() -> DatabaseConnection {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        let schema = Schema::new(db.get_database_backend());
        let stmt = schema.entity_table(turn_usage::Entity);
        db.execute(&stmt).await.unwrap();
        db
    }

    fn hour(h: u32) -> DateTimeUtc {
        sea_orm::prelude::Date::from_ymd_opt(2026, 6, 24)
            .unwrap()
            .and_hms_opt(h, 0, 0)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn truncate_drops_sub_hour_components() {
        let ts = sea_orm::prelude::Date::from_ymd_opt(2026, 6, 24)
            .unwrap()
            .and_hms_opt(9, 37, 42)
            .unwrap()
            .and_utc();
        assert_eq!(truncate_to_hour(ts), hour(9));
    }

    #[tokio::test]
    async fn upsert_accumulates_on_conflict() {
        let db = memory_db().await;
        let delta = TurnUsageDelta {
            relay_received_bytes: 100,
            relay_sent_bytes: 40,
            relay_received_pkts: 2,
            relay_sent_pkts: 1,
            control_received_bytes: 7,
            control_sent_bytes: 3,
            control_received_pkts: 1,
            control_sent_pkts: 1,
        };
        upsert_turn_usage(&db, "dev-1", hour(9), &delta)
            .await
            .unwrap();
        upsert_turn_usage(&db, "dev-1", hour(9), &delta)
            .await
            .unwrap();

        let rows = query_turn_usage(&db, hour(0), hour(23), Granularity::Hour)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].relay_received_bytes, 200);
        assert_eq!(rows[0].relay_sent_bytes, 80);
        assert_eq!(rows[0].relay_received_pkts, 4);
        assert_eq!(rows[0].relay_sent_pkts, 2);
        assert_eq!(rows[0].control_received_bytes, 14);
        assert_eq!(rows[0].control_sent_bytes, 6);
    }

    #[tokio::test]
    async fn distinct_keys_and_range_filter() {
        let db = memory_db().await;
        let d = TurnUsageDelta {
            relay_received_bytes: 10,
            ..Default::default()
        };
        upsert_turn_usage(&db, "dev-1", hour(9), &d).await.unwrap();
        upsert_turn_usage(&db, "dev-2", hour(9), &d).await.unwrap();
        upsert_turn_usage(&db, "dev-1", hour(10), &d).await.unwrap();

        // Range [9,10) keeps only the two hour-9 rows.
        let rows = query_turn_usage(&db, hour(9), hour(10), Granularity::Hour)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.hour_bucket == hour(9).naive_utc()));
    }

    #[tokio::test]
    async fn day_granularity_folds_hours_and_decodes() {
        let db = memory_db().await;
        let d = TurnUsageDelta {
            relay_received_bytes: 10,
            ..Default::default()
        };
        // Two hours on the same UTC day for one device collapse into one day bucket.
        upsert_turn_usage(&db, "dev-1", hour(9), &d).await.unwrap();
        upsert_turn_usage(&db, "dev-1", hour(20), &d).await.unwrap();
        let rows = query_turn_usage(&db, hour(0), hour(23), Granularity::Day)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "both hours fold into one UTC day");
        assert_eq!(rows[0].relay_received_bytes, 20);
        assert_eq!(rows[0].hour_bucket, hour(0).naive_utc());
    }
}
