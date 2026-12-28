//! Process-local pre-aggregation for stateless runtime observations.
//!
//! Runtime events are best-effort: ambiguous database commit failures must
//! never be retried or folded back into the accumulator, otherwise counts
//! could be double-applied.

use std::collections::{BTreeMap, HashMap};

use desk_diagnose_core::model_observability::{
    Attribution, ObservationEvent, ObservationPayload, Purpose,
    aggregate::{self, Contribution, Count, Totals},
    runtime::{RuntimeDefinition, RuntimeLabels},
};

const FIVE_MINUTES_MS: i64 = 300_000;
const HOUR_MS: i64 = 3_600_000;
const WIDTHS: [i64; 2] = [FIVE_MINUTES_MS, HOUR_MS];
const MAX_CLOCK_SKEW_MS: i64 = 300_000;
const MAX_BUFFERED_BUCKETS: usize = 64;
const FLUSH_EVENT_THRESHOLD: u64 = 256;
const FLUSH_BUCKET_THRESHOLD: usize = 8;

#[derive(Debug, Clone)]
pub struct RuntimeNamedEntry {
    pub attribution: Attribution,
    pub probe: bool,
    pub definition: RuntimeDefinition,
    pub labels: RuntimeLabels,
    pub totals: Totals,
    pub event_count: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeOverflowEntry {
    pub probe: bool,
    pub totals: Totals,
    pub event_count: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeGlobalEntry {
    pub probe: bool,
    pub totals: Totals,
    pub event_count: u64,
}

#[derive(Debug, Clone)]
pub struct RuntimeBucketBatch {
    pub granularity_ms: i64,
    pub bucket_ms: i64,
    pub named: Vec<RuntimeNamedEntry>,
    pub overflow: Vec<RuntimeOverflowEntry>,
    pub global: Vec<RuntimeGlobalEntry>,
}

impl RuntimeBucketBatch {
    pub fn event_count(&self) -> u64 {
        let named = self
            .named
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.event_count));
        let overflow = self
            .overflow
            .iter()
            .fold(0u64, |acc, item| acc.saturating_add(item.event_count));
        named.saturating_add(overflow)
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeFlushBatch {
    pub buckets: Vec<RuntimeBucketBatch>,
    pub event_count: u64,
}

type NamedKey = (Attribution, bool, RuntimeDefinition, RuntimeLabels);

#[derive(Default)]
struct BucketAccum {
    named: HashMap<NamedKey, (Totals, u64)>,
    overflow: BTreeMap<bool, (Totals, u64)>,
    global: BTreeMap<bool, (Totals, u64)>,
}

#[derive(Default)]
pub struct RuntimeAccumulator {
    buckets: BTreeMap<(i64, i64), BucketAccum>,
    raw_event_count: u64,
}

pub fn stripped_runtime_contribution(raw: &Contribution) -> Contribution {
    let mut stripped = raw.clone();
    stripped.counts.remove(&Count::RuntimeValue);
    stripped.quantities.clear();
    stripped.duration_ms = None;
    stripped.first_content_ms = None;
    stripped
}

fn add_contribution(target: &mut (Totals, u64), contrib: &Contribution) -> bool {
    let empty = Contribution {
        kind: contrib.kind,
        ..Default::default()
    };
    if target.0.change(&empty, contrib).is_none() {
        return false;
    }
    target.1 = target.1.saturating_add(1);
    true
}

impl RuntimeAccumulator {
    pub fn is_empty(&self) -> bool {
        self.raw_event_count == 0
    }

    pub fn event_count(&self) -> u64 {
        self.raw_event_count
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    pub fn should_flush(&self) -> bool {
        self.raw_event_count >= FLUSH_EVENT_THRESHOLD
            || self.buckets.len() >= FLUSH_BUCKET_THRESHOLD
    }

    pub fn push(&mut self, event: &ObservationEvent, series_per_bucket: u32, now_ms: i64) -> bool {
        let ObservationPayload::Runtime(runtime) = &event.payload else {
            return false;
        };
        if !event.is_bounded()
            || event.started_at_ms < 0
            || event.occurred_at_ms < 0
            || event.started_at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW_MS)
            || event.occurred_at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW_MS)
        {
            return false;
        }
        let target_buckets: [(i64, i64); 2] =
            WIDTHS.map(|width| (width, event.started_at_ms.div_euclid(width) * width));
        let missing = target_buckets
            .iter()
            .filter(|key| !self.buckets.contains_key(key))
            .count();
        if self.buckets.len().saturating_add(missing) > MAX_BUFFERED_BUCKETS {
            return false;
        }
        let raw_contrib = aggregate::contribution(&event.payload, false);
        let stripped = stripped_runtime_contribution(&raw_contrib);
        let probe = event.attribution.purpose == Purpose::Probe;
        let limit = series_per_bucket as usize;
        for bucket_key in target_buckets {
            let bucket = self.buckets.entry(bucket_key).or_default();
            let global_slot = bucket.global.entry(probe).or_default();
            let _ = add_contribution(global_slot, &stripped);
            let named_key = (
                event.attribution.clone(),
                probe,
                runtime.definition,
                runtime.labels.clone(),
            );
            if let Some(existing) = bucket.named.get_mut(&named_key) {
                let _ = add_contribution(existing, &raw_contrib);
            } else if bucket.named.len() < limit {
                let mut slot = (Totals::default(), 0);
                if add_contribution(&mut slot, &raw_contrib) {
                    bucket.named.insert(named_key, slot);
                }
            } else {
                let overflow_slot = bucket.overflow.entry(probe).or_default();
                let _ = add_contribution(overflow_slot, &stripped);
            }
        }
        self.raw_event_count = self.raw_event_count.saturating_add(1);
        true
    }

    pub fn take_batch(&mut self) -> Option<RuntimeFlushBatch> {
        if self.is_empty() {
            return None;
        }
        let raw_buckets = std::mem::take(&mut self.buckets);
        let event_count = std::mem::take(&mut self.raw_event_count);
        let mut buckets = Vec::with_capacity(raw_buckets.len());
        for ((granularity_ms, bucket_ms), accum) in raw_buckets {
            let named = accum
                .named
                .into_iter()
                .map(
                    |((attribution, probe, definition, labels), (totals, event_count))| {
                        RuntimeNamedEntry {
                            attribution,
                            probe,
                            definition,
                            labels,
                            totals,
                            event_count,
                        }
                    },
                )
                .collect();
            let overflow = accum
                .overflow
                .into_iter()
                .map(|(probe, (totals, event_count))| RuntimeOverflowEntry {
                    probe,
                    totals,
                    event_count,
                })
                .collect();
            let global = accum
                .global
                .into_iter()
                .map(|(probe, (totals, event_count))| RuntimeGlobalEntry {
                    probe,
                    totals,
                    event_count,
                })
                .collect();
            buckets.push(RuntimeBucketBatch {
                granularity_ms,
                bucket_ms,
                named,
                overflow,
                global,
            });
        }
        Some(RuntimeFlushBatch {
            buckets,
            event_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_diagnose_core::model_observability::{
        ConfigurationScope, EVENT_SCHEMA_VERSION, ObjectKind, ObservationPhase, Origin, Protocol,
        RuntimeSnapshot, Surface, runtime::RuntimeQuantity,
    };

    fn runtime_event(
        id: &str,
        started_at_ms: i64,
        definition: RuntimeDefinition,
        value: u64,
        duration_ms: Option<u64>,
        quantity: Option<(RuntimeQuantity, u64)>,
    ) -> ObservationEvent {
        ObservationEvent {
            schema_version: EVENT_SCHEMA_VERSION,
            event_id: format!("{id}.ev"),
            object_id: id.into(),
            call_id: None,
            phase: ObservationPhase::Runtime,
            sequence: 0,
            started_at_ms,
            occurred_at_ms: started_at_ms + 10,
            attribution: Attribution {
                provider_id: String::new(),
                model_id: String::new(),
                model_name: String::new(),
                configuration_revision: String::new(),
                contract_revision: "1".into(),
                surface: Surface::Platform,
                purpose: Purpose::Agent,
                origin: Origin::System,
                configuration_scope: ConfigurationScope::Platform,
                protocol: Protocol::Unknown,
            },
            payload: ObservationPayload::Runtime(RuntimeSnapshot {
                definition,
                labels: RuntimeLabels::default(),
                value,
                duration_ms,
                quantities: quantity.into_iter().collect(),
            }),
            relation: None,
        }
    }

    #[test]
    fn accumulates_both_granularities_and_merges_same_series() {
        let now = 1_800_000_000_000i64;
        let mut acc = RuntimeAccumulator::default();
        assert!(acc.push(
            &runtime_event(
                "r1",
                now,
                RuntimeDefinition::TurnStarted,
                2,
                Some(40),
                Some((RuntimeQuantity::InventoryTotal, 5)),
            ),
            256,
            now,
        ));
        assert!(acc.push(
            &runtime_event(
                "r2",
                now + 100,
                RuntimeDefinition::TurnStarted,
                3,
                Some(60),
                Some((RuntimeQuantity::InventoryTotal, 7)),
            ),
            256,
            now + 100,
        ));
        assert_eq!(acc.event_count(), 2);
        assert_eq!(acc.bucket_count(), 2);
        let batch = acc.take_batch().unwrap();
        assert!(acc.is_empty());
        assert_eq!(batch.event_count, 2);
        assert_eq!(batch.buckets.len(), 2);
        for bucket in &batch.buckets {
            assert_eq!(bucket.named.len(), 1);
            assert!(bucket.overflow.is_empty());
            let named = &bucket.named[0];
            assert_eq!(named.event_count, 2);
            assert_eq!(named.totals.counts.get(&Count::RuntimeEvents), Some(&2));
            assert_eq!(named.totals.counts.get(&Count::RuntimeValue), Some(&5));
            let qty = named
                .totals
                .quantities
                .get(&RuntimeQuantity::InventoryTotal)
                .unwrap();
            assert_eq!((qty.count, qty.sum), (2, 12));
            assert_eq!(
                named
                    .totals
                    .other_duration
                    .get(&ObjectKind::Runtime)
                    .unwrap()
                    .count,
                2
            );
            let global = &bucket.global[0];
            assert_eq!(global.totals.counts.get(&Count::RuntimeEvents), Some(&2));
            assert!(!global.totals.counts.contains_key(&Count::RuntimeValue));
            assert!(global.totals.quantities.is_empty());
            assert!(global.totals.other_duration.is_empty());
        }
    }

    #[test]
    fn enforces_series_per_bucket_and_strips_overflow_payload() {
        let now = 1_800_000_000_000i64;
        let mut acc = RuntimeAccumulator::default();
        assert!(acc.push(
            &runtime_event("a", now, RuntimeDefinition::TurnStarted, 10, Some(50), None),
            1,
            now,
        ));
        assert!(acc.push(
            &runtime_event(
                "b",
                now,
                RuntimeDefinition::CompressionStarted,
                99,
                Some(120),
                Some((RuntimeQuantity::Generation, 3))
            ),
            1,
            now,
        ));
        assert!(acc.push(
            &runtime_event("a2", now, RuntimeDefinition::TurnStarted, 5, Some(25), None),
            1,
            now,
        ));
        let batch = acc.take_batch().unwrap();
        for bucket in &batch.buckets {
            assert_eq!(bucket.named.len(), 1);
            assert_eq!(bucket.named[0].definition, RuntimeDefinition::TurnStarted);
            assert_eq!(
                bucket.named[0].totals.counts.get(&Count::RuntimeValue),
                Some(&15)
            );
            assert_eq!(bucket.overflow.len(), 1);
            let overflow = &bucket.overflow[0];
            assert_eq!(overflow.event_count, 1);
            assert_eq!(overflow.totals.counts.get(&Count::RuntimeEvents), Some(&1));
            assert!(!overflow.totals.counts.contains_key(&Count::RuntimeValue));
            assert!(overflow.totals.quantities.is_empty());
            assert!(overflow.totals.other_duration.is_empty());
        }
    }

    #[test]
    fn rejects_invalid_timestamps_and_respects_bucket_cap() {
        let now = 1_800_000_000_000i64;
        let mut acc = RuntimeAccumulator::default();
        assert!(!acc.push(
            &runtime_event("neg", -1, RuntimeDefinition::TurnStarted, 1, None, None),
            16,
            now,
        ));
        assert!(!acc.push(
            &runtime_event(
                "future",
                now + 400_000,
                RuntimeDefinition::TurnStarted,
                1,
                None,
                None
            ),
            16,
            now,
        ));
        assert!(acc.is_empty());
        let mut accepted = 0usize;
        for hour in 0..40i64 {
            if acc.push(
                &runtime_event(
                    &format!("h-{hour}"),
                    now - hour * HOUR_MS,
                    RuntimeDefinition::TurnStarted,
                    1,
                    None,
                    None,
                ),
                16,
                now,
            ) {
                accepted += 1;
            }
        }
        assert!(accepted <= MAX_BUFFERED_BUCKETS / 2);
        assert!(acc.bucket_count() <= MAX_BUFFERED_BUCKETS);
    }
}
