//! Bounded observation persistence, atomic projection and retention.

use crate::config::connection::{DatabaseConnection, DatabaseTransaction};
mod cleanup;
mod correction;
mod correction_group;
mod protocol_correction;
mod relation;
mod resources;
mod unassociated;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use crate::config::ConfigConnection;
use desk_diagnose_core::model_observability::capacity::{CLEANUP_BATCH_ROWS, retention_priority};
use desk_diagnose_core::model_observability::{
    aggregate::{self, Contribution, MergeResult, Totals},
    *,
};
use desk_signal_facade::{
    model::model_metrics::*,
    service::model_metrics::{
        record,
        runtime_accumulator::{
            RuntimeAccumulator, RuntimeBucketBatch, stripped_runtime_contribution,
        },
        tag,
    },
};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, TransactionTrait,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::STORE_SCHEMA_VERSION;
use super::entity::{
    model_metric_compact as compact, model_metric_event as event, model_metric_health as health,
    model_metric_record as detail, model_metric_rollup as rollup, model_metric_state as settings,
};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 86_400_000;

const MAX_PROJECTION_JSON_BYTES: usize = 64 * 1024;

pub fn encode<T: Serialize>(value: &T) -> Result<String, DbErr> {
    let value = serde_json::to_string(value)
        .map_err(|_| DbErr::Custom("metrics encoding failed".into()))?;
    if value.len() > MAX_PROJECTION_JSON_BYTES {
        return Err(DbErr::Custom("metrics projection size unavailable".into()));
    }
    Ok(value)
}

pub fn decode<T: DeserializeOwned>(value: &str) -> Result<T, DbErr> {
    if value.len() > MAX_PROJECTION_JSON_BYTES {
        return Err(DbErr::Custom("metrics projection size unavailable".into()));
    }
    serde_json::from_str(value).map_err(|_| DbErr::Custom("metrics format unavailable".into()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDimensions {
    pub outcome: desk_diagnose_core::approval_observation::ReviewOutcome,
    pub source_kind: String,
    pub session_kind: desk_diagnose_core::approval_observation::SessionKind,
    pub reason: Option<desk_diagnose_core::approval_observation::ReviewReason>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesDimensions {
    pub attribution: Option<Attribution>,
    pub probe: bool,
    pub tool: Option<String>,
    pub runtime_definition: Option<runtime::RuntimeDefinition>,
    pub runtime_labels: Option<runtime::RuntimeLabels>,
    pub approval: Option<ApprovalDimensions>,
    pub other: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Assignment {
    key: String,
    width: i64,
    bucket: i64,
    series_kind: String,
    object_kind: String,
    dimensions: SeriesDimensions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompactState {
    event: ObservationEvent,
    assignments: Vec<Assignment>,
    correction: Option<correction::CorrectionState>,
    group: Option<correction_group::GroupMetadata>,
    protocol_correction: Option<protocol_correction::ProtocolState>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct BudgetTracker {
    compact_rows: i64,
    detail_rows: i64,
    rollup_rows: i64,
}

impl BudgetTracker {
    fn new(compact_rows: i64, detail_rows: i64, rollup_rows: i64) -> Self {
        Self {
            compact_rows,
            detail_rows,
            rollup_rows,
        }
    }

    pub(super) fn try_add_compact(&mut self, delta: i64, limit: u32) -> bool {
        let next = self.compact_rows.saturating_add(delta);
        if delta > 0 && next > i64::from(limit) {
            return false;
        }
        self.compact_rows = next.max(0);
        true
    }

    pub(super) fn try_add_detail(&mut self, delta: i64, limit: u32) -> bool {
        let next = self.detail_rows.saturating_add(delta);
        if delta > 0 && next > i64::from(limit) {
            return false;
        }
        self.detail_rows = next.max(0);
        true
    }

    pub(super) fn try_add_rollup(&mut self, delta: i64, limit: u32) -> bool {
        let next = self.rollup_rows.saturating_add(delta);
        if delta > 0 && next > i64::from(limit) {
            return false;
        }
        self.rollup_rows = next.max(0);
        true
    }

    pub(super) fn release_detail(&mut self, delta: i64) {
        self.detail_rows = self.detail_rows.saturating_sub(delta).max(0);
    }
}

#[derive(Clone)]
pub struct Store {
    pub db: DatabaseConnection,
    pub manager: bool,
    pub node_id: String,
    soft_event_rows: Arc<AtomicI64>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BatchResult {
    pub applied: u32,
    pub discarded: u32,
    pub outside_window: u32,
    pub last_received_ms: Option<i64>,
}

impl Store {
    pub fn new(db: DatabaseConnection, manager: bool, node_id: String) -> Self {
        Self {
            db,
            manager,
            node_id,
            soft_event_rows: Arc::new(AtomicI64::new(-1)),
        }
    }

    pub async fn initialize_settings(&self, now: i64) -> Result<MetricsSettings, DbErr> {
        settings::Entity::insert(settings::ActiveModel {
            id: Set(1),
            schema_version: Set(STORE_SCHEMA_VERSION),
            available_from_ms: Set(now),
            updated_at_ms: Set(now),
            frozen_before_ms: Set(0),
            coverage_partial: Set(false),
            event_rows: Set(0),
            compact_rows: Set(0),
            detail_rows: Set(0),
            rollup_rows: Set(0),
            event_cleanup_active: Set(false),
            compact_cleanup_active: Set(false),
            detail_cleanup_active: Set(false),
            rollup_cleanup_active: Set(false),
            trimmed_details: Set(0),
            dropped_pending_events: Set(0),
            rollup_trim_before_ms: Set(0),
            physical_allocated_bytes: Set(None),
            physical_sampled_at_ms: Set(None),
        })
        .on_conflict(
            OnConflict::column(settings::Column::Id)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await?;
        let runtime = settings::Entity::find_by_id(1)
            .one(&self.db)
            .await?
            .ok_or_else(|| DbErr::Custom("metrics runtime state unavailable".into()))?;
        if runtime.schema_version != STORE_SCHEMA_VERSION {
            return Err(DbErr::Custom(format!(
                "metrics store schema version {}, expected {STORE_SCHEMA_VERSION}",
                runtime.schema_version
            )));
        }
        self.load_settings().await
    }

    pub async fn load_settings(&self) -> Result<MetricsSettings, DbErr> {
        Ok(self.db.config_read().await.model_metrics.clone())
    }

    pub async fn save_settings(
        &self,
        value: MetricsSettings,
        _now: i64,
    ) -> Result<Option<MetricsSettings>, DbErr> {
        crate::config::save_metrics(self.db.config_context(), value).await
    }

    pub async fn refresh_watermarks(&self) -> Result<(), DbErr> {
        let read_db = self.db.read();
        let (_, config) = resources::load_configuration(&read_db, &read_db).await?;
        let counted = resources::bounded_row_count(
            &read_db,
            "model_metric_event",
            i64::from(config.event_row_budget),
        )
        .await?;
        self.soft_event_rows.store(counted, Ordering::Relaxed);
        Ok(())
    }

    pub async fn persist(&self, events: &[ObservationEvent], now: i64) -> Result<u32, DbErr> {
        if events.len() > 100 {
            return Err(DbErr::Custom("metrics batch exceeds budget".into()));
        }
        if events.is_empty() {
            return Ok(0);
        }
        let read_db = self.db.read();
        let (_, config) = resources::load_configuration(&read_db, &read_db).await?;
        let mut runtime_acc = RuntimeAccumulator::default();
        let mut business = Vec::with_capacity(events.len());
        let mut discarded = 0u32;
        for observed in events {
            if matches!(observed.payload, ObservationPayload::Runtime(_)) {
                if !runtime_acc.push(observed, config.series_per_bucket, now) {
                    discarded += 1;
                }
            } else {
                business.push(observed);
            }
        }
        if let Some(flush) = runtime_acc.take_batch() {
            discarded =
                discarded.saturating_add(self.persist_runtime_rollups(&flush.buckets, now).await?);
        }
        if business.is_empty() {
            if discarded > 0 {
                resources::partial(&self.db).await?;
            }
            return Ok(discarded);
        }
        let event_limit = i64::from(config.event_row_budget);
        let txn = self.db.begin().await?;
        let mut event_rows =
            resources::bounded_row_count(&txn, "model_metric_event", event_limit).await?;
        let mut mark_partial = discarded > 0;
        for observed in business {
            let payload = encode(observed)?;
            if !observed.is_bounded() || payload.len() > MAX_EVENT_BYTES {
                discarded += 1;
                mark_partial = true;
                continue;
            }
            let slot = format!(
                "{}.{}.{}",
                observed.object_id, observed.phase as u8, observed.sequence
            );
            let stored = event::Entity::find()
                .filter(
                    Condition::any()
                        .add(event::Column::EventId.eq(&observed.event_id))
                        .add(event::Column::PhaseSlot.eq(&slot)),
                )
                .all(&txn)
                .await?;
            if !stored.is_empty() {
                if !same_fact(&stored, observed) {
                    discarded += 1;
                    mark_partial = true;
                }
                continue;
            }
            if event_rows.saturating_add(1) > event_limit {
                discarded += 1;
                mark_partial = true;
                continue;
            }
            let association_alias = observed
                .relation
                .as_ref()
                .map(ObservationRelation::source_object_id);
            let inserted = event::Entity::insert(event::ActiveModel {
                event_id: Set(observed.event_id.clone()),
                object_id: Set(observed.object_id.clone()),
                phase_slot: Set(slot.clone()),
                payload_json: Set(payload),
                schema_version: Set(EVENT_SCHEMA_VERSION as i32),
                received_at_ms: Set(now),
                occurred_at_ms: Set(observed.occurred_at_ms),
                applied: Set(false),
                binding: Set(match &observed.relation {
                    Some(ObservationRelation::Bind(_)) => 3,
                    Some(ObservationRelation::Correction {
                        fact:
                            desk_diagnose_core::model_observability::correction::CorrectionFact::Feedback {
                                ..
                            },
                        ..
                    }) => 3,
                    Some(ObservationRelation::Correction {
                        fact:
                            desk_diagnose_core::model_observability::correction::CorrectionFact::Projected {
                                ..
                            },
                        ..
                    }) => 2,
                    Some(ObservationRelation::Correction { .. }) => 1,
                    Some(ObservationRelation::ProtocolCorrection {
                        fact:
                            desk_diagnose_core::model_observability::protocol_correction::ProtocolCorrectionFact::Feedback {
                                ..
                            },
                        ..
                    }) => 3,
                    Some(ObservationRelation::ProtocolCorrection {
                        fact:
                            desk_diagnose_core::model_observability::protocol_correction::ProtocolCorrectionFact::Projected {
                                ..
                            },
                        ..
                    }) => 2,
                    Some(ObservationRelation::ProtocolCorrection { .. }) => 1,
                    Some(ObservationRelation::Link { .. }) => 2,
                    Some(
                        ObservationRelation::ResolveOperation(_)
                        | ObservationRelation::ResolveTool(_),
                    ) if observed.phase == ObservationPhase::Dispatched => 1,
                    _ => 0,
                }),
                association_pending: Set(false),
                association_alias: Set(association_alias),
                requires_operation_start: Set(matches!(
                    &observed.relation,
                    Some(ObservationRelation::ResolveStartedOperation(_))
                )),
                next_association_at_ms: Set(0),
                discarded_reason: Set(None),
                ..Default::default()
            })
            .on_conflict(OnConflict::new().do_nothing().to_owned())
            .exec_without_returning(&txn)
            .await?;
            if inserted > 0 {
                event_rows = event_rows.saturating_add(1);
            } else {
                let stored = event::Entity::find()
                    .filter(
                        Condition::any()
                            .add(event::Column::EventId.eq(&observed.event_id))
                            .add(event::Column::PhaseSlot.eq(&slot)),
                    )
                    .all(&txn)
                    .await?;
                if !same_fact(&stored, observed) {
                    discarded += 1;
                    mark_partial = true;
                }
            }
        }
        if mark_partial {
            resources::partial(&txn).await?;
        }
        txn.commit().await?;
        self.soft_event_rows.store(event_rows, Ordering::Relaxed);
        Ok(discarded)
    }

    pub async fn persist_runtime_rollups(
        &self,
        buckets: &[RuntimeBucketBatch],
        now: i64,
    ) -> Result<u32, DbErr> {
        if buckets.is_empty() {
            return Ok(0);
        }
        struct PendingRuntimeRow {
            width: i64,
            bucket: i64,
            series_kind: &'static str,
            dimensions: SeriesDimensions,
            totals: Totals,
            events: u64,
        }
        let txn = self.db.begin_named().await?;
        let (settings_row, config) = resources::load_configuration(&txn, &self.db).await?;
        let mut discarded_5m = 0u64;
        let mut discarded_1h = 0u64;
        let mut pending: BTreeMap<String, PendingRuntimeRow> = BTreeMap::new();
        let object_kind = tag(&ObjectKind::Runtime);
        let merge_pending = |map: &mut BTreeMap<String, PendingRuntimeRow>,
                             key: String,
                             width: i64,
                             bucket: i64,
                             series_kind: &'static str,
                             dimensions: SeriesDimensions,
                             totals: &Totals,
                             events: u64|
         -> Result<(), DbErr> {
            let entry = map.entry(key).or_insert_with(|| PendingRuntimeRow {
                width,
                bucket,
                series_kind,
                dimensions,
                totals: Totals::default(),
                events: 0,
            });
            entry
                .totals
                .sum(totals)
                .ok_or_else(|| DbErr::Custom("metrics arithmetic unavailable".into()))?;
            entry.events = entry.events.saturating_add(events);
            Ok(())
        };
        let mut seen = BTreeSet::new();
        for batch in buckets {
            if !seen.insert((batch.granularity_ms, batch.bucket_ms)) {
                return Err(DbErr::Custom("duplicate runtime bucket in batch".into()));
            }
            if batch.bucket_ms < settings_row.frozen_before_ms
                || batch.bucket_ms < settings_row.rollup_trim_before_ms
                || batch.bucket_ms.saturating_add(batch.granularity_ms)
                    <= settings_row.available_from_ms
            {
                if batch.granularity_ms == HOUR {
                    discarded_1h = discarded_1h.saturating_add(batch.event_count());
                } else {
                    discarded_5m = discarded_5m.saturating_add(batch.event_count());
                }
                continue;
            }
            let mut used_named = rollup::Entity::find()
                .filter(rollup::Column::BucketMs.eq(batch.bucket_ms))
                .filter(rollup::Column::GranularityMs.eq(batch.granularity_ms))
                .filter(rollup::Column::SeriesKind.eq("runtime"))
                .filter(rollup::Column::Other.eq(false))
                .count(&txn)
                .await?;
            let named_keys: Vec<(SeriesDimensions, String)> = batch
                .named
                .iter()
                .map(|entry| {
                    let dims = SeriesDimensions {
                        attribution: Some(entry.attribution.clone()),
                        probe: entry.probe,
                        tool: None,
                        runtime_definition: Some(entry.definition),
                        runtime_labels: Some(entry.labels.clone()),
                        approval: None,
                        other: false,
                    };
                    let key = series_key(
                        batch.granularity_ms,
                        batch.bucket_ms,
                        "runtime",
                        &object_kind,
                        &dims,
                    )?;
                    Ok((dims, key))
                })
                .collect::<Result<_, DbErr>>()?;
            let existing_keys: BTreeSet<String> = if named_keys.is_empty() {
                BTreeSet::new()
            } else {
                rollup::Entity::find()
                    .select_only()
                    .column(rollup::Column::SeriesKey)
                    .filter(
                        rollup::Column::SeriesKey.is_in(named_keys.iter().map(|(_, k)| k.clone())),
                    )
                    .into_tuple::<String>()
                    .all(&txn)
                    .await?
                    .into_iter()
                    .collect()
            };
            for (entry, (dims, key)) in batch.named.iter().zip(named_keys) {
                let already_exists = existing_keys.contains(&key) || pending.contains_key(&key);
                if already_exists || used_named < u64::from(config.series_per_bucket) {
                    if !already_exists {
                        used_named += 1;
                    }
                    merge_pending(
                        &mut pending,
                        key,
                        batch.granularity_ms,
                        batch.bucket_ms,
                        "runtime",
                        dims,
                        &entry.totals,
                        entry.event_count,
                    )?;
                } else {
                    let other_dims = SeriesDimensions {
                        attribution: None,
                        probe: entry.probe,
                        tool: None,
                        runtime_definition: None,
                        runtime_labels: None,
                        approval: None,
                        other: true,
                    };
                    let other_key = series_key(
                        batch.granularity_ms,
                        batch.bucket_ms,
                        "runtime",
                        &object_kind,
                        &other_dims,
                    )?;
                    let stripped = stripped_runtime_contribution(&entry.totals.contribution());
                    let mut other_totals = Totals::default();
                    let empty = Contribution {
                        kind: ObjectKind::Runtime,
                        ..Default::default()
                    };
                    other_totals
                        .change(&empty, &stripped)
                        .ok_or_else(|| DbErr::Custom("metrics arithmetic unavailable".into()))?;
                    merge_pending(
                        &mut pending,
                        other_key,
                        batch.granularity_ms,
                        batch.bucket_ms,
                        "runtime",
                        other_dims,
                        &other_totals,
                        entry.event_count,
                    )?;
                }
            }
            for overflow in &batch.overflow {
                let other_dims = SeriesDimensions {
                    attribution: None,
                    probe: overflow.probe,
                    tool: None,
                    runtime_definition: None,
                    runtime_labels: None,
                    approval: None,
                    other: true,
                };
                let other_key = series_key(
                    batch.granularity_ms,
                    batch.bucket_ms,
                    "runtime",
                    &object_kind,
                    &other_dims,
                )?;
                merge_pending(
                    &mut pending,
                    other_key,
                    batch.granularity_ms,
                    batch.bucket_ms,
                    "runtime",
                    other_dims,
                    &overflow.totals,
                    overflow.event_count,
                )?;
            }
            for global in &batch.global {
                let global_dims = SeriesDimensions {
                    attribution: None,
                    probe: global.probe,
                    tool: None,
                    runtime_definition: None,
                    runtime_labels: None,
                    approval: None,
                    other: false,
                };
                let global_key = series_key(
                    batch.granularity_ms,
                    batch.bucket_ms,
                    "global",
                    &object_kind,
                    &global_dims,
                )?;
                merge_pending(
                    &mut pending,
                    global_key,
                    batch.granularity_ms,
                    batch.bucket_ms,
                    "global",
                    global_dims,
                    &global.totals,
                    global.event_count,
                )?;
            }
        }
        if !pending.is_empty() {
            let empty_totals_json = encode(&Totals::default())?;
            let keys: Vec<String> = pending.keys().cloned().collect();
            for (key, item) in &pending {
                let dimensions = encode(&item.dimensions)?;
                let attr = item.dimensions.attribution.as_ref();
                let provider_id = attr.map(|a| a.provider_id.clone());
                let model_id = attr.map(|a| a.model_id.clone());
                let surface = attr.map(|a| tag(&a.surface));
                let purpose = attr.map(|a| tag(&a.purpose));
                let origin = attr.map(|a| tag(&a.origin));
                let contract_revision = attr.map(|a| a.contract_revision.clone());
                let runtime_category = item
                    .dimensions
                    .runtime_definition
                    .map(|value| tag(&value.category()));
                let runtime_definition =
                    item.dimensions.runtime_definition.map(|value| tag(&value));
                rollup::Entity::insert(rollup::ActiveModel {
                    series_key: Set(key.clone()),
                    bucket_ms: Set(item.bucket),
                    granularity_ms: Set(item.width),
                    series_kind: Set(item.series_kind.into()),
                    object_kind: Set(object_kind.clone()),
                    dimensions_json: Set(dimensions),
                    totals_json: Set(empty_totals_json.clone()),
                    provider_id: Set(provider_id),
                    model_id: Set(model_id),
                    surface: Set(surface),
                    purpose: Set(purpose),
                    origin: Set(origin),
                    contract_revision: Set(contract_revision),
                    tool: Set(None),
                    probe: Set(item.dimensions.probe),
                    other: Set(item.dimensions.other),
                    runtime_category: Set(runtime_category),
                    runtime_definition: Set(runtime_definition),
                    partial: Set(item.dimensions.other),
                    frozen: Set(false),
                    updated_at_ms: Set(now),
                    ..Default::default()
                })
                .on_conflict(
                    OnConflict::column(rollup::Column::SeriesKey)
                        .do_nothing()
                        .to_owned(),
                )
                .exec_without_returning(&txn)
                .await?;
            }
            let rows = rollup::Entity::find()
                .filter(rollup::Column::SeriesKey.is_in(keys))
                .order_by_asc(rollup::Column::SeriesKey)
                .all(&txn)
                .await?;
            for row in rows {
                let Some(delta) = pending.get(&row.series_key) else {
                    continue;
                };
                if row.frozen {
                    if delta.series_kind == "runtime" {
                        if delta.width == HOUR {
                            discarded_1h = discarded_1h.saturating_add(delta.events);
                        } else {
                            discarded_5m = discarded_5m.saturating_add(delta.events);
                        }
                    }
                    continue;
                }
                let mut totals: Totals = decode(&row.totals_json)?;
                totals
                    .sum(&delta.totals)
                    .ok_or_else(|| DbErr::Custom("metrics arithmetic unavailable".into()))?;
                let encoded = encode(&totals)?;
                rollup::Entity::update_many()
                    .col_expr(rollup::Column::TotalsJson, Expr::value(encoded))
                    .col_expr(
                        rollup::Column::Partial,
                        Expr::value(row.partial || delta.dimensions.other),
                    )
                    .col_expr(rollup::Column::UpdatedAtMs, Expr::value(now))
                    .filter(rollup::Column::Id.eq(row.id))
                    .exec(&txn)
                    .await?;
            }
        }
        let discarded = discarded_5m.max(discarded_1h);
        if discarded > 0 {
            resources::partial(&txn).await?;
        }
        txn.commit().await?;
        Ok(u32::try_from(discarded).unwrap_or(u32::MAX))
    }

    pub async fn aggregate(&self, now: i64) -> Result<BatchResult, DbErr> {
        {
            let read_db = self.db.read();
            let has_unapplied = event::Entity::find()
                .select_only()
                .column(event::Column::Id)
                .filter(event::Column::Applied.eq(false))
                .limit(1)
                .into_tuple::<i64>()
                .one(&read_db)
                .await?
                .is_some();
            if !has_unapplied
                && self
                    .association_candidates(&read_db, now, 1)
                    .await?
                    .is_empty()
            {
                return Ok(BatchResult::default());
            }
        }
        let txn = self.db.begin_named().await?;
        // Total per-transaction budget is <= 16 rows (pending + recovery) so a
        // single SQLite write transaction stays brief under backlog.
        const PENDING_BUDGET: usize = 12;
        const PENDING_PER_PRIORITY: u64 = 3;
        const RECOVERY_WITH_PENDING: u64 = 4;
        const RECOVERY_ONLY: u64 = 16;
        let mut pending = Vec::with_capacity(PENDING_BUDGET);
        for priority in [3, 2, 1, 0] {
            pending.extend(
                event::Entity::find()
                    .filter(event::Column::Applied.eq(false))
                    .filter(event::Column::Binding.eq(priority))
                    .order_by_asc(event::Column::Id)
                    .limit(PENDING_PER_PRIORITY)
                    .all(&txn)
                    .await?,
            );
        }
        if pending.len() < PENDING_BUDGET {
            let remaining_limit = PENDING_BUDGET - pending.len();
            let mut remaining = event::Entity::find().filter(event::Column::Applied.eq(false));
            if !pending.is_empty() {
                remaining =
                    remaining.filter(event::Column::Id.is_not_in(pending.iter().map(|row| row.id)));
            }
            pending.extend(
                remaining
                    .order_by_desc(event::Column::Binding)
                    .order_by_asc(event::Column::Id)
                    .limit(remaining_limit as u64)
                    .all(&txn)
                    .await?,
            );
        }
        pending.sort_by_key(|row| (std::cmp::Reverse(row.binding), row.id));
        let (config_row, config, early_candidates) = if pending.is_empty() {
            let candidates = self
                .association_candidates(&txn, now, RECOVERY_ONLY)
                .await?;
            if candidates.is_empty() {
                txn.commit().await?;
                return Ok(BatchResult::default());
            }
            let (config_row, config) = resources::load_configuration(&txn, &self.db).await?;
            (config_row, config, Some(candidates))
        } else {
            let (config_row, config) = resources::load_configuration(&txn, &self.db).await?;
            (config_row, config, None)
        };
        let compact_rows = resources::bounded_row_count(
            &txn,
            "model_metric_compact",
            i64::from(config.compact_row_budget),
        )
        .await?;
        let detail_rows = resources::bounded_row_count(
            &txn,
            "model_metric_record",
            i64::from(config.detail_row_budget),
        )
        .await?;
        let rollup_rows = resources::bounded_row_count(
            &txn,
            "model_metric_rollup",
            i64::from(config.rollup_row_budget),
        )
        .await?;
        let mut budget = BudgetTracker::new(compact_rows, detail_rows, rollup_rows);
        let mut result = BatchResult::default();
        let cfg = (&config_row, &config);
        for row in pending {
            self.process_event(&txn, &row, cfg, &mut budget, now, &mut result)
                .await?;
        }
        // Recovery shares the total transaction budget and runs after new prerequisites.
        let candidates = match early_candidates {
            Some(candidates) => candidates,
            None => {
                self.association_candidates(&txn, now, RECOVERY_WITH_PENDING)
                    .await?
            }
        };
        for row in candidates {
            self.process_event(&txn, &row, cfg, &mut budget, now, &mut result)
                .await?;
        }
        if result.discarded > 0 {
            resources::partial(&txn).await?;
        }
        txn.commit().await?;
        Ok(result)
    }

    async fn process_event(
        &self,
        txn: &DatabaseTransaction,
        row: &event::Model,
        cfg: (&settings::Model, &MetricsSettings),
        budget: &mut BudgetTracker,
        now: i64,
        result: &mut BatchResult,
    ) -> Result<(), DbErr> {
        let (config_row, config) = cfg;
        result.last_received_ms = Some(
            result
                .last_received_ms
                .map_or(row.received_at_ms, |time| time.max(row.received_at_ms)),
        );
        let raw = match decode::<ObservationEvent>(&row.payload_json) {
            Ok(value) if value.is_bounded() => value,
            _ => {
                self.finish_association(txn, row, budget, Some("invalid_format"))
                    .await?;
                result.discarded += 1;
                return Ok(());
            }
        };
        if raw.occurred_at_ms < 0
            || raw.started_at_ms < 0
            || raw.occurred_at_ms > now.saturating_add(300_000)
        {
            self.end_unassociated(txn, row, now, AssociationGapState::Unavailable)
                .await?;
            self.finish_association(txn, row, budget, Some("clock_skew"))
                .await?;
            result.discarded += 1;
            return Ok(());
        }
        if row.association_pending
            && row.received_at_ms < now.saturating_sub(i64::from(config.mutable_days) * DAY)
        {
            self.end_unassociated(txn, row, now, AssociationGapState::OutsideWindow)
                .await?;
            self.finish_association(txn, row, budget, Some("outside_window"))
                .await?;
            result.discarded += 1;
            result.outside_window += 1;
            return Ok(());
        }
        let resolution = match self.resolve_relation(txn, raw.clone()).await {
            Ok(resolution) => resolution,
            Err(DbErr::Custom(_)) => relation::Resolution::Unavailable,
            Err(error) => return Err(error),
        };
        let observed = match resolution {
            relation::Resolution::Resolved(value) => value,
            relation::Resolution::Ignored => {
                self.finish_association(txn, row, budget, None).await?;
                result.applied += 1;
                return Ok(());
            }
            unresolved => {
                let (missing, state, source, pending) = match unresolved {
                    relation::Resolution::Pending => (
                        AssociationGapKind::Attribution,
                        AssociationGapState::Waiting,
                        None,
                        true,
                    ),
                    relation::Resolution::PendingSource(source, missing) => {
                        (missing, AssociationGapState::Waiting, Some(source), true)
                    }
                    relation::Resolution::Conflict => (
                        AssociationGapKind::Attribution,
                        AssociationGapState::Conflict,
                        None,
                        false,
                    ),
                    relation::Resolution::Unavailable => (
                        AssociationGapKind::Attribution,
                        AssociationGapState::Unavailable,
                        None,
                        false,
                    ),
                    relation::Resolution::Resolved(_) | relation::Resolution::Ignored => {
                        unreachable!()
                    }
                };
                let reason = match self
                    .prepare_unassociated(txn, row, &raw, now, missing, state, source.as_ref())
                    .await
                {
                    Ok(None) => {
                        if pending {
                            None
                        } else {
                            Some(if state == AssociationGapState::Conflict {
                                "association_conflict"
                            } else {
                                "association_unavailable"
                            })
                        }
                    }
                    Ok(Some(prepared)) => {
                        let isolated = txn.begin().await?;
                        let mut next_budget = budget.clone();
                        match self
                            .apply_unassociated(&isolated, config, &mut next_budget, now, prepared)
                            .await
                        {
                            Ok(()) => {
                                isolated.commit().await?;
                                *budget = next_budget;
                                if pending {
                                    None
                                } else {
                                    Some(if state == AssociationGapState::Conflict {
                                        "association_conflict"
                                    } else {
                                        "association_unavailable"
                                    })
                                }
                            }
                            Err(DbErr::Custom(_)) => {
                                isolated.rollback().await?;
                                Some("projection_unavailable")
                            }
                            Err(error) => {
                                isolated.rollback().await?;
                                return Err(error);
                            }
                        }
                    }
                    Err(DbErr::Custom(_)) => Some("projection_unavailable"),
                    Err(error) => return Err(error),
                };
                if pending && reason.is_none() {
                    event::Entity::update_many()
                        .set(event::ActiveModel {
                            applied: Set(true),
                            association_pending: Set(true),
                            next_association_at_ms: Set(if row.association_pending {
                                desk_signal_facade::service::model_metrics::unassociated::next_association_retry_ms(
                                    row.received_at_ms,
                                    now,
                                )
                            } else {
                                now
                            }),
                            discarded_reason: Set(None),
                            ..Default::default()
                        })
                        .filter(event::Column::Id.eq(row.id))
                        .exec(txn)
                        .await?;
                } else {
                    self.finish_association(txn, row, budget, reason).await?;
                    result.discarded += 1;
                }
                return Ok(());
            }
        };
        let reason = if !observed.is_bounded() {
            Some("invalid_format")
        } else if observed.started_at_ms > now.saturating_add(300_000)
            || observed.occurred_at_ms > now.saturating_add(300_000)
        {
            Some("clock_skew")
        } else if observed.started_at_ms < config_row.available_from_ms {
            Some("before_capture")
        } else if observed.started_at_ms < config_row.frozen_before_ms
            || observed.started_at_ms < now.saturating_sub(i64::from(config.mutable_days) * DAY)
        {
            result.outside_window += 1;
            Some("outside_window")
        } else {
            let isolated = txn.begin().await?;
            let mut next_budget = budget.clone();
            match self
                .apply(&isolated, &observed, config, &mut next_budget, now)
                .await
            {
                Ok(None) => {
                    isolated.commit().await?;
                    *budget = next_budget;
                    None
                }
                Ok(Some(reason)) => {
                    isolated.rollback().await?;
                    Some(reason)
                }
                Err(DbErr::Custom(_)) => {
                    isolated.rollback().await?;
                    Some("projection_unavailable")
                }
                Err(error) => {
                    isolated.rollback().await?;
                    return Err(error);
                }
            }
        };
        if row.association_pending && reason.is_some() {
            self.end_unassociated(
                txn,
                row,
                now,
                if reason == Some("outside_window") {
                    AssociationGapState::OutsideWindow
                } else {
                    AssociationGapState::Unavailable
                },
            )
            .await?;
        }
        self.finish_association(txn, row, budget, reason).await?;
        if reason.is_some() {
            result.discarded += 1;
        } else {
            result.applied += 1;
        }
        Ok(())
    }

    async fn apply(
        &self,
        txn: &DatabaseTransaction,
        observed: &ObservationEvent,
        config: &MetricsSettings,
        budget: &mut BudgetTracker,
        now: i64,
    ) -> Result<Option<&'static str>, DbErr> {
        if let Some(ObservationRelation::ProtocolCorrection { fact, .. }) = &observed.relation {
            return self
                .apply_protocol_correction(txn, observed, config, budget, now, fact)
                .await;
        }
        if let Some(ObservationRelation::Correction { fact, .. }) = &observed.relation {
            return self
                .apply_correction(txn, observed, config, budget, now, fact)
                .await;
        }
        if let Some(reason) = self
            .apply_state(txn, observed, config, budget, now, None)
            .await?
        {
            return Ok(Some(reason));
        }
        self.sync_correction_conclusion(txn, &observed.object_id, config, budget, now)
            .await?;
        self.sync_correction_groups(txn, &observed.object_id, config, budget, now)
            .await?;
        Ok(None)
    }

    async fn apply_state(
        &self,
        txn: &DatabaseTransaction,
        observed: &ObservationEvent,
        config: &MetricsSettings,
        budget: &mut BudgetTracker,
        now: i64,
        correction: Option<correction::CorrectionState>,
    ) -> Result<Option<&'static str>, DbErr> {
        self.apply_state_with_group(txn, observed, config, budget, now, correction, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_state_with_group(
        &self,
        txn: &DatabaseTransaction,
        observed: &ObservationEvent,
        config: &MetricsSettings,
        budget: &mut BudgetTracker,
        now: i64,
        correction: Option<correction::CorrectionState>,
        group: Option<Option<correction_group::GroupMetadata>>,
    ) -> Result<Option<&'static str>, DbErr> {
        self.apply_state_metadata(txn, observed, config, budget, now, correction, group, None)
            .await
    }

    // Independent correction axes preserve omitted, cleared and changed metadata.
    #[allow(clippy::too_many_arguments)]
    async fn apply_state_metadata(
        &self,
        txn: &DatabaseTransaction,
        observed: &ObservationEvent,
        config: &MetricsSettings,
        budget: &mut BudgetTracker,
        now: i64,
        correction: Option<correction::CorrectionState>,
        group: Option<Option<correction_group::GroupMetadata>>,
        protocol: Option<protocol_correction::ProtocolState>,
    ) -> Result<Option<&'static str>, DbErr> {
        let existing = compact::Entity::find_by_id(&observed.object_id)
            .one(txn)
            .await?;
        let (mut state, mut old, revision, trimmed) = if let Some(row) = &existing {
            let state: CompactState = decode(&row.snapshot_json)?;
            let old: Contribution = decode(&row.contribution_json)?;
            (state, old, row.state_revision, row.detail_trimmed)
        } else {
            let assignments = self.assignments(txn, observed, config).await?;
            (
                CompactState {
                    event: observed.clone(),
                    assignments,
                    correction: None,
                    group: None,
                    protocol_correction: None,
                },
                Contribution::default(),
                0,
                false,
            )
        };
        let correction_changed = correction
            .as_ref()
            .is_some_and(|incoming| state.correction.as_ref() != Some(incoming));
        if correction_changed {
            state.correction = correction;
        }
        let protocol_changed = protocol
            .as_ref()
            .is_some_and(|incoming| state.protocol_correction.as_ref() != Some(incoming));
        if let Some(protocol) = protocol {
            state.protocol_correction = Some(protocol);
        }
        let group_changed = group
            .as_ref()
            .is_some_and(|incoming| state.group != *incoming);
        if let Some(group) = group {
            state.group = group;
        }
        let previous_event = state.event.clone();
        if existing.is_some() {
            match aggregate::merge(&mut state.event, observed) {
                MergeResult::Duplicate
                    if !correction_changed && !group_changed && !protocol_changed =>
                {
                    if let Some(ObservationRelation::Bind(alias)) = &observed.relation {
                        self.bind_relation(txn, config, budget, alias, &state.event, now)
                            .await?;
                    }
                    return Ok(None);
                }
                MergeResult::Conflict => return Ok(Some("state_conflict")),
                MergeResult::Applied | MergeResult::Duplicate => {}
            }
        }
        if existing.is_some() && matches!(&state.event.payload, ObservationPayload::Approval(_)) {
            let old_dims = match &previous_event.payload {
                ObservationPayload::Approval(v) => {
                    Some((&v.source_kind, v.session_kind, v.reason, v.outcome))
                }
                _ => None,
            };
            let new_dims = match &state.event.payload {
                ObservationPayload::Approval(v) => {
                    Some((&v.source_kind, v.session_kind, v.reason, v.outcome))
                }
                _ => None,
            };
            if previous_event.attribution != state.event.attribution || old_dims != new_dims {
                for assigned in &state.assignments {
                    let row = rollup::Entity::find()
                        .filter(rollup::Column::SeriesKey.eq(&assigned.key))
                        .one(txn)
                        .await?
                        .ok_or_else(|| DbErr::Custom("approval rollup missing".into()))?;
                    if row.frozen {
                        return Ok(Some("outside_window"));
                    }
                    let mut totals: Totals = decode(&row.totals_json)?;
                    totals
                        .change(
                            &old,
                            &Contribution {
                                kind: old.kind,
                                ..Default::default()
                            },
                        )
                        .ok_or_else(|| DbErr::Custom("approval arithmetic unavailable".into()))?;
                    let encoded = encode(&totals)?;
                    rollup::Entity::update_many()
                        .col_expr(rollup::Column::TotalsJson, Expr::value(encoded))
                        .filter(rollup::Column::Id.eq(row.id))
                        .exec(txn)
                        .await?;
                }
                state.assignments = self.assignments(txn, &state.event, config).await?;
                old = Contribution::default();
            }
        }
        if !self.manager
            && !state
                .assignments
                .iter()
                .any(|a| a.series_kind.starts_with("usage_"))
            && let ObservationPayload::Call(call) = &state.event.payload
            && let Some(metered_at) = call.metered_at_ms
        {
            let mut usage_event = state.event.clone();
            usage_event.started_at_ms = metered_at;
            let usage_assignments = self.assignments(txn, &usage_event, config).await?;
            state
                .assignments
                .extend(usage_assignments.into_iter().filter_map(|mut a| {
                    if a.series_kind != "global" && a.series_kind != "model" {
                        return None;
                    }
                    a.series_kind = format!("usage_{}", a.series_kind);
                    a.key = series_key(
                        a.width,
                        a.bucket,
                        &a.series_kind,
                        &a.object_kind,
                        &a.dimensions,
                    )
                    .ok()?;
                    Some(a)
                }));
        }
        let mut new = aggregate::contribution(&state.event.payload, !self.manager);
        if let Some(group) = &state.group {
            if !group.is_bounded(&state.event.object_id) {
                return Err(DbErr::Custom("metrics correction group unavailable".into()));
            }
            if let Some(summary) = &group.summary {
                summary.contribute(&mut new);
            }
        }
        let mut sorted_assignments = state.assignments.clone();
        sorted_assignments.sort_by(|a, b| a.key.cmp(&b.key));
        let mut prepared = Vec::with_capacity(sorted_assignments.len());
        let mut missing = 0i64;
        for assigned in &sorted_assignments {
            let current = rollup::Entity::find()
                .filter(rollup::Column::SeriesKey.eq(&assigned.key))
                .one(txn)
                .await?;
            let mut totals = current
                .as_ref()
                .map(|row| decode::<Totals>(&row.totals_json))
                .transpose()?
                .unwrap_or_default();
            if current.as_ref().is_some_and(|row| row.frozen) {
                return Ok(Some("outside_window"));
            }
            let previous =
                contribution_axis(&old, &assigned.series_kind, assigned.dimensions.other);
            let incoming =
                contribution_axis(&new, &assigned.series_kind, assigned.dimensions.other);
            if totals.change(&previous, &incoming).is_none() {
                return Err(DbErr::Custom("metrics arithmetic unavailable".into()));
            }
            let dimensions = encode(&assigned.dimensions)?;
            let totals = encode(&totals)?;
            let attr = assigned.dimensions.attribution.as_ref();
            let provider_id = attr.map(|a| a.provider_id.clone());
            let model_id = attr.map(|a| a.model_id.clone());
            let surface = attr.map(|a| tag(&a.surface));
            let purpose = attr.map(|a| tag(&a.purpose));
            let origin = attr.map(|a| tag(&a.origin));
            let contract_revision = attr.map(|a| a.contract_revision.clone());
            let runtime_category = assigned
                .dimensions
                .runtime_definition
                .map(|value| tag(&value.category()));
            let runtime_definition = assigned
                .dimensions
                .runtime_definition
                .map(|value| tag(&value));
            if current.is_none() {
                missing += 1;
            }
            prepared.push(rollup::ActiveModel {
                series_key: Set(assigned.key.clone()),
                bucket_ms: Set(assigned.bucket),
                granularity_ms: Set(assigned.width),
                series_kind: Set(assigned.series_kind.clone()),
                object_kind: Set(assigned.object_kind.clone()),
                dimensions_json: Set(dimensions),
                totals_json: Set(totals),
                provider_id: Set(provider_id),
                model_id: Set(model_id),
                surface: Set(surface),
                purpose: Set(purpose),
                origin: Set(origin),
                contract_revision: Set(contract_revision),
                tool: Set(assigned.dimensions.tool.clone()),
                probe: Set(assigned.dimensions.probe),
                other: Set(assigned.dimensions.other),
                runtime_category: Set(runtime_category),
                runtime_definition: Set(runtime_definition),
                partial: Set(
                    assigned.dimensions.other || current.as_ref().is_some_and(|row| row.partial)
                ),
                frozen: Set(false),
                updated_at_ms: Set(now),
                ..Default::default()
            });
        }
        let snapshot = encode(&state)?;
        let contribution = encode(&new)?;
        let kind = tag(&state.event.payload.kind());
        if !budget.try_add_rollup(missing, config.rollup_row_budget) {
            return Ok(Some("rollup_budget"));
        }
        if existing.is_none() && !budget.try_add_compact(1, config.compact_row_budget) {
            return Ok(Some("compact_budget"));
        }
        for active in prepared {
            rollup::Entity::insert(active)
                .on_conflict(
                    OnConflict::column(rollup::Column::SeriesKey)
                        .update_columns([
                            rollup::Column::TotalsJson,
                            rollup::Column::Partial,
                            rollup::Column::UpdatedAtMs,
                        ])
                        .to_owned(),
                )
                .exec_without_returning(txn)
                .await?;
        }
        let mut trimmed = trimmed;
        if !trimmed
            && !matches!(&state.event.payload, ObservationPayload::Approval(_))
            && state.event.started_at_ms >= now.saturating_sub(i64::from(config.detail_days) * DAY)
        {
            let current = detail::Entity::find_by_id(&observed.object_id)
                .one(txn)
                .await?;
            let session_link = state.event.session_link();
            let projected = record(&state.event, false);
            let snapshot = encode(&state.event)?;
            if current.is_some() || budget.try_add_detail(1, config.detail_row_budget) {
                detail::Entity::insert(detail::ActiveModel {
                    object_id: Set(projected.id),
                    session_link: Set(session_link.map(str::to_owned)),
                    call_id: Set(projected.call_id),
                    kind: Set(projected.kind),
                    provider_id: Set(projected.provider_id),
                    model_id: Set(projected.model_id),
                    purpose: Set(projected.purpose),
                    surface: Set(projected.surface),
                    origin: Set(projected.origin),
                    contract_revision: Set(projected.contract_revision),
                    tool: Set(projected.tool),
                    outcome: Set(projected.outcome),
                    output: Set(projected.output),
                    issue: Set(projected.input_issue),
                    duration_ms: Set(projected
                        .duration_ms
                        .and_then(|value| i64::try_from(value).ok())),
                    first_content_ms: Set(projected
                        .first_content_ms
                        .and_then(|value| i64::try_from(value).ok())),
                    permission: Set(projected.permission),
                    dispatched: Set(projected.dispatched),
                    retention_priority: Set(retention_priority(&state.event.payload)),
                    correction_group_observed: Set(state.group.is_some()),
                    started_at_ms: Set(Some(state.event.started_at_ms)),
                    received_at_ms: Set(current.as_ref().map_or(now, |row| row.received_at_ms)),
                    updated_at_ms: Set(now),
                    snapshot_json: Set(snapshot),
                })
                .on_conflict(
                    OnConflict::column(detail::Column::ObjectId)
                        .update_columns([
                            detail::Column::SnapshotJson,
                            detail::Column::SessionLink,
                            detail::Column::UpdatedAtMs,
                            detail::Column::Outcome,
                            detail::Column::Output,
                            detail::Column::Issue,
                            detail::Column::DurationMs,
                            detail::Column::FirstContentMs,
                            detail::Column::Permission,
                            detail::Column::Dispatched,
                            detail::Column::RetentionPriority,
                            detail::Column::CorrectionGroupObserved,
                        ])
                        .to_owned(),
                )
                .exec_without_returning(txn)
                .await?;
            } else {
                trimmed = true;
                resources::add_trimmed_details(txn, 1).await?;
            }
        }
        compact::Entity::insert(compact::ActiveModel {
            object_id: Set(observed.object_id.clone()),
            call_id: Set(state.event.call_id.clone()),
            kind: Set(kind),
            started_at_ms: Set(state.event.started_at_ms),
            updated_at_ms: Set(now),
            snapshot_json: Set(snapshot),
            contribution_json: Set(contribution),
            state_revision: Set(revision
                .checked_add(1)
                .ok_or_else(|| DbErr::Custom("metrics state revision exhausted".into()))?),
            detail_trimmed: Set(trimmed),
        })
        .on_conflict(
            OnConflict::column(compact::Column::ObjectId)
                .update_columns([
                    compact::Column::SnapshotJson,
                    compact::Column::ContributionJson,
                    compact::Column::StateRevision,
                    compact::Column::UpdatedAtMs,
                    compact::Column::DetailTrimmed,
                ])
                .to_owned(),
        )
        .exec_without_returning(txn)
        .await?;
        if let Some(ObservationRelation::Bind(alias)) = &observed.relation {
            self.bind_relation(txn, config, budget, alias, &state.event, now)
                .await?;
        }
        Ok(None)
    }

    async fn assignments(
        &self,
        txn: &DatabaseTransaction,
        observed: &ObservationEvent,
        config: &MetricsSettings,
    ) -> Result<Vec<Assignment>, DbErr> {
        let probe = observed.attribution.purpose == Purpose::Probe;
        let mut dimensions = vec![(
            "global",
            SeriesDimensions {
                attribution: None,
                probe,
                tool: None,
                runtime_definition: None,
                runtime_labels: None,
                approval: None,
                other: false,
            },
        )];
        if let ObservationPayload::Approval(review) = &observed.payload {
            dimensions = vec![(
                "approval",
                SeriesDimensions {
                    attribution: Some(observed.attribution.clone()),
                    probe: false,
                    tool: None,
                    runtime_definition: None,
                    runtime_labels: None,
                    approval: Some(ApprovalDimensions {
                        outcome: review.outcome,
                        source_kind: review.source_kind.clone(),
                        session_kind: review.session_kind,
                        reason: review.reason,
                    }),
                    other: false,
                },
            )];
        }
        if let ObservationPayload::Runtime(runtime) = &observed.payload {
            dimensions.push((
                "runtime",
                SeriesDimensions {
                    attribution: Some(observed.attribution.clone()),
                    probe,
                    tool: None,
                    runtime_definition: Some(runtime.definition),
                    runtime_labels: Some(runtime.labels.clone()),
                    approval: None,
                    other: false,
                },
            ));
        } else if !matches!(&observed.payload, ObservationPayload::Approval(_)) {
            dimensions.push((
                "model",
                SeriesDimensions {
                    attribution: Some(observed.attribution.clone()),
                    probe,
                    tool: None,
                    runtime_definition: None,
                    runtime_labels: None,
                    approval: None,
                    other: false,
                },
            ));
            let tool_key = match &observed.payload {
                ObservationPayload::Tool(tool) => Some(&tool.tool_key),
                ObservationPayload::Operation(operation) => operation.tool_key.as_ref(),
                _ => None,
            };
            if let Some(tool_key) = tool_key {
                dimensions.push((
                    "tool",
                    SeriesDimensions {
                        attribution: Some(observed.attribution.clone()),
                        probe,
                        tool: Some(tool_key.clone()),
                        runtime_definition: None,
                        runtime_labels: None,
                        approval: None,
                        other: false,
                    },
                ));
            }
        }
        let mut result = Vec::new();
        for width in [300_000, HOUR] {
            let bucket = observed.started_at_ms.div_euclid(width) * width;
            for (series_kind, original) in &dimensions {
                let mut dims = original.clone();
                let object_kind = tag(&observed.payload.kind());
                let mut key = series_key(width, bucket, series_kind, &object_kind, &dims)?;
                if *series_kind != "global"
                    && rollup::Entity::find()
                        .filter(rollup::Column::SeriesKey.eq(&key))
                        .one(txn)
                        .await?
                        .is_none()
                {
                    let used = rollup::Entity::find()
                        .filter(rollup::Column::BucketMs.eq(bucket))
                        .filter(rollup::Column::GranularityMs.eq(width))
                        .filter(rollup::Column::SeriesKind.is_not_in(["global", "runtime"]))
                        .filter(rollup::Column::Other.eq(false))
                        .count(txn)
                        .await?;
                    if used >= u64::from(config.series_per_bucket) {
                        dims = SeriesDimensions {
                            attribution: None,
                            probe,
                            tool: None,
                            runtime_definition: None,
                            runtime_labels: None,
                            approval: None,
                            other: true,
                        };
                        key = series_key(width, bucket, series_kind, &object_kind, &dims)?;
                    }
                }
                result.push(Assignment {
                    key,
                    width,
                    bucket,
                    series_kind: (*series_kind).into(),
                    object_kind,
                    dimensions: dims,
                });
            }
        }
        Ok(result)
    }

    pub async fn report_health(
        &self,
        health: &desk_signal_facade::service::model_metrics::collector::WriterHealth,
    ) -> Result<(), DbErr> {
        if self.node_id.is_empty()
            || self.node_id.len() > 128
            || self.node_id.chars().any(char::is_control)
        {
            return Err(DbErr::Custom("metrics node identity unavailable".into()));
        }
        let txn = self.db.begin().await?;
        resources::load_configuration(&txn, &self.db).await?;
        // Bound metadata independently inside the reserved component allowance.
        if health::Entity::find_by_id(&self.node_id)
            .one(&txn)
            .await?
            .is_none()
            && health::Entity::find().count(&txn).await? >= 128
        {
            resources::partial(&txn).await?;
            txn.commit().await?;
            return Err(DbErr::Custom(
                "metrics node health capacity unavailable".into(),
            ));
        }
        health::Entity::insert(health::ActiveModel {
            node_id: Set(self.node_id.clone()),
            reported_at_ms: Set(health.reported_at_ms),
            state: Set(tag(&health.state)),
            persisted_at_ms: Set(health.last_persisted_ms),
            aggregated_at_ms: Set(health.last_aggregated_ms),
            dropped_events: Set(health.dropped.to_string()),
            discarded_events: Set(health.discarded.to_string()),
            config_revision: Set(health.settings_revision.clone()),
            reason: Set(health.reason.map(str::to_owned)),
        })
        .on_conflict(
            OnConflict::column(health::Column::NodeId)
                .update_columns([
                    health::Column::ReportedAtMs,
                    health::Column::State,
                    health::Column::PersistedAtMs,
                    health::Column::AggregatedAtMs,
                    health::Column::DroppedEvents,
                    health::Column::DiscardedEvents,
                    health::Column::ConfigRevision,
                    health::Column::Reason,
                ])
                .to_owned(),
        )
        .exec_without_returning(&txn)
        .await?;
        txn.commit().await?;
        Ok(())
    }

    pub(super) async fn estimated_table_rows<C: sea_orm::ConnectionTrait>(
        &self,
        conn: &C,
        table: &str,
        budget: u32,
    ) -> Result<i64, DbErr> {
        resources::bounded_row_count(conn, table, i64::from(budget)).await
    }

    pub async fn record_physical_allocation(&self, bytes: i64, now: i64) -> Result<(), DbErr> {
        if bytes < 0 {
            return Err(DbErr::Custom(
                "metrics physical measurement unavailable".into(),
            ));
        }
        if let Some((existing_bytes, sampled_at)) = settings::Entity::find()
            .select_only()
            .columns([
                settings::Column::PhysicalAllocatedBytes,
                settings::Column::PhysicalSampledAtMs,
            ])
            .filter(settings::Column::Id.eq(1))
            .into_tuple::<(Option<i64>, Option<i64>)>()
            .one(&self.db.read())
            .await?
            && existing_bytes == Some(bytes)
            && sampled_at.is_some_and(|ts| now.saturating_sub(ts) < 300_000)
        {
            return Ok(());
        }
        settings::Entity::update_many()
            .set(settings::ActiveModel {
                physical_allocated_bytes: Set(Some(bytes)),
                physical_sampled_at_ms: Set(Some(now)),
                ..Default::default()
            })
            .filter(settings::Column::Id.eq(1))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}

fn same_fact(rows: &[event::Model], observed: &ObservationEvent) -> bool {
    let [row] = rows else { return false };
    decode(&row.payload_json).is_ok_and(|stored| {
        desk_signal_facade::service::model_metrics::projection::same_fact(stored, observed)
    })
}

fn series_key(
    width: i64,
    bucket: i64,
    series_kind: &str,
    object_kind: &str,
    dimensions: &SeriesDimensions,
) -> Result<String, DbErr> {
    let identity = encode(&(width, bucket, series_kind, object_kind, dimensions))?;
    Ok(format!("{:x}", Sha256::digest(identity.as_bytes())))
}

#[async_trait::async_trait]
impl desk_signal_facade::service::model_metrics::collector::MetricsBackend for Store {
    async fn settings(&self) -> Result<MetricsSettings, ()> {
        self.initialize_settings(jiff::Timestamp::now().as_millisecond())
            .await
            .map_err(storage_failure!("initialize settings"))
    }
    async fn persist(&self, events: &[ObservationEvent], now: i64) -> Result<u32, ()> {
        Store::persist(self, events, now)
            .await
            .map_err(storage_failure!("persist"))
    }
    async fn persist_runtime_rollups(
        &self,
        batch: &[RuntimeBucketBatch],
        now: i64,
    ) -> Result<u32, ()> {
        Store::persist_runtime_rollups(self, batch, now)
            .await
            .map_err(storage_failure!("persist runtime rollups"))
    }
    async fn refresh_watermarks(&self, _now: i64) -> Result<(), ()> {
        Store::refresh_watermarks(self)
            .await
            .map_err(storage_failure!("refresh watermarks"))
    }
    async fn aggregate(
        &self,
        now: i64,
    ) -> Result<desk_signal_facade::service::model_metrics::collector::AggregateProgress, ()> {
        let started = std::time::Instant::now();
        let mut total = BatchResult::default();
        for batch in 0..4 {
            let result = Store::aggregate(self, now)
                .await
                .map_err(storage_failure!("aggregate"))?;
            let progressed = result.applied > 0 || result.discarded > 0;
            total.applied = total.applied.saturating_add(result.applied);
            total.discarded = total.discarded.saturating_add(result.discarded);
            if let Some(received) = result.last_received_ms {
                total.last_received_ms = Some(
                    total
                        .last_received_ms
                        .map_or(received, |prev| prev.max(received)),
                );
            }
            if !progressed || started.elapsed() >= std::time::Duration::from_millis(200) {
                break;
            }
            if batch < 3 {
                tokio::task::yield_now().await;
            }
        }
        Ok(
            desk_signal_facade::service::model_metrics::collector::AggregateProgress {
                applied: total.applied,
                discarded: total.discarded,
                last_received_ms: total.last_received_ms,
            },
        )
    }
    async fn cleanup(&self, now: i64) -> Result<(), ()> {
        Store::cleanup(self, now)
            .await
            .map_err(storage_failure!("cleanup"))
    }
    async fn report(
        &self,
        health: &desk_signal_facade::service::model_metrics::collector::WriterHealth,
    ) -> Result<(), ()> {
        self.report_health(health)
            .await
            .map_err(storage_failure!("report health"))
    }
}

fn contribution_axis(value: &Contribution, series_kind: &str, other: bool) -> Contribution {
    use aggregate::Count;
    let usage = series_kind.starts_with("usage_");
    let mut result = value.clone();
    result.counts.retain(|key, _| {
        let token = matches!(
            key,
            Count::MeteredCalls
                | Count::InputTokens
                | Count::OutputTokens
                | Count::CacheReadTokens
                | Count::CacheWriteTokens
        );
        if usage { token } else { !token }
    });
    if usage {
        result.duration_ms = None;
        result.first_content_ms = None;
        result.quantities.clear();
        result.error_counts.clear();
    }
    if value.kind == ObjectKind::Runtime && (series_kind == "global" || other) {
        result.counts.remove(&Count::RuntimeValue);
        result.quantities.clear();
        result.duration_ms = None;
        result.first_content_ms = None;
    }
    result
}

#[cfg(test)]
mod tests {
    mod end_to_end;
    async fn fixture_store(now: i64) -> super::Store {
        let db = crate::config::test_support::Database::connect("sqlite::memory:")
            .await
            .unwrap();
        crate::model_metrics::runtime::create_schema(&db)
            .await
            .unwrap();
        let store = super::Store::new(db, false, "first-node".into());
        store.initialize_settings(now).await.unwrap();
        store
    }
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/model_metrics_store.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/model_metrics_correction.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/model_metrics_protocol_correction.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/model_metrics_unassociated.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../signal-facade/tests/fixtures/approval_metrics.rs"
    ));

    #[tokio::test]
    async fn idle_ticks_avoid_state_writes_while_due_associations_progress() {
        let now = 472_223 * HOUR;
        let store = fixture_store(now).await;
        // Initialize the freeze boundary once, then verify 65s of idle ticks produce zero state writes.
        store.cleanup(now).await.unwrap();
        let initial_state = settings::Entity::find_by_id(1)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        let data_version = async |db: &DatabaseConnection| -> i64 {
            use sea_orm::ConnectionTrait;
            db.query_one_raw(sea_orm::Statement::from_string(
                db.get_database_backend(),
                "PRAGMA data_version".to_string(),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "data_version")
            .unwrap()
        };
        let initial_version = data_version(&store.db).await;
        for step in 1..=65 {
            let ts = now + step * 1_000;
            assert_eq!(store.aggregate(ts).await.unwrap(), BatchResult::default());
            store.cleanup(ts).await.unwrap();
            store.refresh_watermarks().await.unwrap();
        }
        let after_state = settings::Entity::find_by_id(1)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_state, initial_state);
        assert_eq!(data_version(&store.db).await, initial_version);

        store
            .record_physical_allocation(4096, now + 1_000)
            .await
            .unwrap();
        store
            .record_physical_allocation(4096, now + 60_000)
            .await
            .unwrap();
        let settings_row = settings::Entity::find_by_id(1)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settings_row.physical_sampled_at_ms, Some(now + 1_000));
        // Updated byte size or >= 300s interval writes again.
        store
            .record_physical_allocation(8192, now + 65_000)
            .await
            .unwrap();
        let settings_row = settings::Entity::find_by_id(1)
            .one(&store.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settings_row.physical_allocated_bytes, Some(8192));
        assert_eq!(settings_row.physical_sampled_at_ms, Some(now + 65_000));

        // Seed compact + a delayed due association_pending event and verify aggregate wakes up.
        compact::ActiveModel {
            object_id: Set("op-1".into()),
            call_id: Set(None),
            kind: Set("binding".into()),
            started_at_ms: Set(now),
            updated_at_ms: Set(now),
            snapshot_json: Set("{}".into()),
            contribution_json: Set("{}".into()),
            state_revision: Set(1),
            detail_trimmed: Set(false),
        }
        .insert(&store.db)
        .await
        .unwrap();
        let retry_at = now + 10_000;
        event::ActiveModel {
            event_id: Set("ev-delayed-assoc".into()),
            phase_slot: Set("slot-delayed".into()),
            binding: Set(0),
            object_id: Set("call-missing".into()),
            occurred_at_ms: Set(now),
            received_at_ms: Set(now),
            payload_json: Set("{}".into()),
            schema_version: Set(EVENT_SCHEMA_VERSION as i32),
            applied: Set(true),
            association_pending: Set(true),
            association_alias: Set(Some("op-1".into())),
            requires_operation_start: Set(false),
            next_association_at_ms: Set(retry_at),
            ..Default::default()
        }
        .insert(&store.db)
        .await
        .unwrap();
        // Before retry_at, aggregate still skips touching the pending row.
        assert_eq!(
            store.aggregate(retry_at - 1).await.unwrap(),
            BatchResult::default()
        );
        // At retry_at, association_candidates is non-empty and processes the event.
        let due_result = store.aggregate(retry_at).await.unwrap();
        assert_eq!(due_result.discarded, 1);
    }
}
