use super::*;
use desk_diagnose_core::model_observability::{
    CallSnapshot, ConfigurationScope, EVENT_SCHEMA_VERSION, ObservationPayload, ObservationPhase,
    Origin, OutputOutcome, Protocol, Purpose, RequestOutcome, RuntimeSnapshot, Surface,
    runtime::{RuntimeDefinition, RuntimeLabels},
};
use std::sync::Mutex;

fn event(index: usize, runtime: bool) -> ObservationEvent {
    let id = format!("collector-test-{index}");
    ObservationEvent {
        schema_version: EVENT_SCHEMA_VERSION,
        event_id: format!("{id}.terminal"),
        object_id: id,
        call_id: None,
        phase: ObservationPhase::Terminal,
        sequence: 0,
        started_at_ms: 1_000,
        occurred_at_ms: 1_100,
        attribution: Attribution {
            provider_id: "provider".into(),
            model_id: "model".into(),
            model_name: "Test model".into(),
            configuration_revision: "1".into(),
            contract_revision: "1".into(),
            purpose: Purpose::Agent,
            surface: Surface::Agent,
            origin: Origin::User,
            configuration_scope: ConfigurationScope::Local,
            protocol: Protocol::OpenAiChatCompletions,
        },
        relation: None,
        payload: if runtime {
            ObservationPayload::Runtime(RuntimeSnapshot {
                definition: RuntimeDefinition::ActionLogPersistFailure,
                labels: RuntimeLabels::default(),
                value: 1,
                duration_ms: None,
                quantities: Default::default(),
            })
        } else {
            ObservationPayload::Call(CallSnapshot {
                outcome: RequestOutcome::Returned,
                output: OutputOutcome::Accepted,
                ..Default::default()
            })
        },
    }
}

#[derive(Default)]
struct Backend {
    persist_mode: AtomicU64,
    runtime_mode: AtomicU64,
    settings_failed: AtomicBool,
    idle_aggregate: AtomicBool,
    persist_calls: AtomicU64,
    runtime_calls: AtomicU64,
    batches: Mutex<Vec<Vec<ObservationEvent>>>,
    runtime_batches: Mutex<Vec<Vec<RuntimeBucketBatch>>>,
    health: Mutex<Vec<WriterHealth>>,
}

#[async_trait]
impl MetricsBackend for Backend {
    async fn settings(&self) -> Result<MetricsSettings, ()> {
        if self.settings_failed.load(Ordering::Relaxed) {
            Err(())
        } else {
            Ok(MetricsSettings::defaults(false))
        }
    }
    async fn persist(&self, events: &[ObservationEvent], _now: i64) -> Result<u32, ()> {
        self.persist_calls.fetch_add(1, Ordering::Relaxed);
        match self.persist_mode.load(Ordering::Relaxed) {
            1 => Err(()),
            2 => std::future::pending().await,
            3 => panic!("isolated observation worker failure"),
            _ => {
                self.batches.lock().unwrap().push(events.to_vec());
                Ok(0)
            }
        }
    }
    async fn persist_runtime_rollups(
        &self,
        batch: &[RuntimeBucketBatch],
        _now_ms: i64,
    ) -> Result<u32, ()> {
        self.runtime_calls.fetch_add(1, Ordering::Relaxed);
        match self.runtime_mode.load(Ordering::Relaxed) {
            1 => Err(()),
            2 => std::future::pending().await,
            _ => {
                self.runtime_batches.lock().unwrap().push(batch.to_vec());
                Ok(0)
            }
        }
    }
    async fn aggregate(&self, now: i64) -> Result<AggregateProgress, ()> {
        if self.idle_aggregate.load(Ordering::Relaxed) {
            return Ok(AggregateProgress::default());
        }
        Ok(AggregateProgress {
            last_received_ms: Some(now),
            ..Default::default()
        })
    }
    async fn cleanup(&self, _now: i64) -> Result<(), ()> {
        Ok(())
    }
    async fn report(&self, health: &WriterHealth) -> Result<(), ()> {
        self.health.lock().unwrap().push(health.clone());
        Ok(())
    }
}

async fn yield_worker() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn configuration_failure_does_not_enable_capture() {
    let (collector, _receiver) = Collector::channel();
    assert!(!collector.enabled());
    collector.refresh(MetricsSettings::defaults(false));
    assert!(collector.enabled());
    let mut disabled = MetricsSettings::defaults(false);
    disabled.enabled = false;
    collector.refresh(disabled);
    assert!(!collector.enabled());
    collector.cache.write().unwrap().loaded = Some(Instant::now() - Duration::from_secs(61));
    assert_eq!(collector.state(), ComponentState::CacheExpired);
    assert!(!collector.enabled());
}

#[test]
fn full_queues_drop_only_observations_and_keep_a_separate_runtime_share() {
    let (collector, receiver) = Collector::channel();
    collector.refresh(MetricsSettings::defaults(false));
    for index in 0..QUEUE_CAPACITY {
        collector.submit(event(index, false));
    }
    for index in 0..LOW_PRIORITY_CAPACITY + 1 {
        collector.submit(event(10_000 + index, true));
    }
    assert_eq!(
        receiver.critical.len(),
        QUEUE_CAPACITY - LOW_PRIORITY_CAPACITY
    );
    assert_eq!(receiver.ordinary.len(), LOW_PRIORITY_CAPACITY);
    assert_eq!(collector.dropped(), LOW_PRIORITY_CAPACITY as u64 + 1);
    assert!(collector.enabled());
}

#[tokio::test(start_paused = true)]
async fn a_burst_drains_without_one_second_per_batch_and_runtime_facts_are_preaggregated() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    assert!(collector.enabled());
    let now = now_ms();
    let started = Instant::now();
    for index in 0..600 {
        collector.submit(event(index, false));
    }
    for index in 0..120 {
        let mut runtime_ev = event(1_000 + index, true);
        runtime_ev.started_at_ms = now;
        runtime_ev.occurred_at_ms = now;
        collector.submit(runtime_ev);
    }
    yield_worker().await;
    {
        let batches = backend.batches.lock().unwrap();
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 600);
        assert!(batches.iter().all(|batch| batch.len() <= 100));
        assert!(
            batches
                .iter()
                .flatten()
                .all(|event| !matches!(event.payload, ObservationPayload::Runtime(_)))
        );
        let ids: std::collections::BTreeSet<_> = batches
            .iter()
            .flatten()
            .map(|event| &event.event_id)
            .collect();
        assert_eq!(ids.len(), 600);
    }
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(collector.dropped(), 0);
    collector.shutdown().await;
    worker.await.unwrap();
    assert_eq!(collector.state(), ComponentState::Unavailable);
    let runtime_batches = backend.runtime_batches.lock().unwrap();
    assert!(!runtime_batches.is_empty());
    let flushed_events: u64 = runtime_batches
        .iter()
        .flat_map(|b| b.iter())
        .filter(|b| b.granularity_ms == 3_600_000)
        .map(RuntimeBucketBatch::event_count)
        .sum();
    assert_eq!(flushed_events, 120);
}

#[tokio::test(start_paused = true)]
async fn ambiguous_runtime_commit_is_never_retried_and_marks_degraded() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.runtime_mode.store(1, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    let now = now_ms();
    for index in 0..5 {
        let mut runtime_ev = event(index, true);
        runtime_ev.started_at_ms = now;
        runtime_ev.occurred_at_ms = now;
        collector.submit(runtime_ev);
    }
    yield_worker().await;
    tokio::time::advance(Duration::from_secs(3)).await;
    yield_worker().await;
    assert_eq!(backend.runtime_calls.load(Ordering::Relaxed), 1);
    assert!(
        backend
            .health
            .lock()
            .unwrap()
            .iter()
            .any(|h| h.state == ComponentState::Degraded && h.discarded == 5)
    );
    // Subsequent ticks do not replay the failed batch.
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(2)).await;
        yield_worker().await;
    }
    assert_eq!(backend.runtime_calls.load(Ordering::Relaxed), 1);
    // New events still flush cleanly once storage recovers.
    backend.runtime_mode.store(0, Ordering::Relaxed);
    let mut next_ev = event(99, true);
    next_ev.started_at_ms = now;
    next_ev.occurred_at_ms = now;
    collector.submit(next_ev);
    tokio::time::advance(Duration::from_secs(2)).await;
    yield_worker().await;
    assert_eq!(backend.runtime_calls.load(Ordering::Relaxed), 2);
    collector.shutdown().await;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_batches_have_bounded_retries_and_later_calls_can_be_observed() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.persist_mode.store(1, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    for index in 0..10 {
        collector.submit(event(index, false));
    }
    yield_worker().await;
    for _ in 0..20 {
        tokio::time::advance(Duration::from_secs(1)).await;
        yield_worker().await;
    }
    assert_eq!(backend.persist_calls.load(Ordering::Relaxed), 3);
    assert!(backend.batches.lock().unwrap().is_empty());
    assert!(
        backend
            .health
            .lock()
            .unwrap()
            .iter()
            .any(|health| health.discarded == 10)
    );
    backend.persist_mode.store(0, Ordering::Relaxed);
    collector.submit(event(100, false));
    yield_worker().await;
    assert_eq!(
        backend
            .batches
            .lock()
            .unwrap()
            .iter()
            .map(Vec::len)
            .sum::<usize>(),
        1
    );
    assert_eq!(backend.persist_calls.load(Ordering::Relaxed), 4);
    collector.shutdown().await;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_hung_writer_cannot_hold_the_caller_or_shutdown_indefinitely() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.persist_mode.store(2, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    collector.submit(event(0, false));
    yield_worker().await;
    assert_eq!(backend.persist_calls.load(Ordering::Relaxed), 1);
    let business = async {
        collector.submit(event(1, false));
        "original model result"
    };
    assert_eq!(business.await, "original model result");
    let started = Instant::now();
    collector.shutdown().await;
    assert!(started.elapsed() <= Duration::from_secs(7));
    // The caller's shutdown bound does not depend on an in-flight observation
    // transaction reaching its timeout. The detached worker still has a bound.
    tokio::time::timeout(Duration::from_secs(4), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(backend.health.lock().unwrap().last().unwrap().discarded >= 2);
}

#[tokio::test(start_paused = true)]
async fn an_observation_worker_panic_stops_capture_without_panicking_the_caller() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.persist_mode.store(3, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend));
    yield_worker().await;
    collector.submit(event(0, false));
    worker.await.unwrap();
    assert_eq!(collector.state(), ComponentState::Unavailable);
    assert!(!collector.enabled());
    collector.submit(event(1, false));
    assert_eq!(collector.dropped(), 1);
    collector.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_configuration_read_does_not_reenable_an_expired_cache() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.settings_failed.store(true, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    assert_eq!(collector.state(), ComponentState::Unavailable);
    assert!(!collector.enabled());
    backend.settings_failed.store(false, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(15)).await;
    yield_worker().await;
    assert!(collector.enabled());
    backend.settings_failed.store(true, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(61)).await;
    yield_worker().await;
    assert_eq!(collector.state(), ComponentState::CacheExpired);
    assert!(!collector.enabled());
    collector.shutdown().await;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_health_heartbeats_are_throttled_over_65_seconds() {
    let (collector, receiver) = Collector::channel();
    let backend = Arc::new(Backend::default());
    backend.idle_aggregate.store(true, Ordering::Relaxed);
    let worker = tokio::spawn(run(collector.clone(), receiver, backend.clone()));
    yield_worker().await;
    let baseline = backend.health.lock().unwrap().len();
    for _ in 0..65 {
        tokio::time::advance(Duration::from_secs(1)).await;
        yield_worker().await;
    }
    let reports = backend.health.lock().unwrap().len() - baseline;
    // Initial report + 30s heartbeat intervals over 65s must stay <= 4 reports (vs ~65 without throttle).
    assert!(
        reports <= 4,
        "expected <= 4 idle health reports, got {reports}"
    );
    collector.shutdown().await;
    worker.await.unwrap();
}

#[test]
fn refresh_updates_cache_even_after_write_access_releases() {
    let (collector, _receiver) = Collector::channel();
    let settings = MetricsSettings::defaults(false);
    collector.refresh(settings.clone());
    assert!(collector.enabled());
    let mut updated = settings;
    updated.enabled = false;
    collector.refresh(updated);
    assert!(!collector.enabled());
}
