//! Start subagent mailbox turns and main-conversation wakes. Each turn holds
//! only its own conversation's lease.
use super::*;
use crate::agent_subagent_store::{MailboxCandidate, SubAgentStore, SubAgentTurn, WakeCandidate};
use desk_agent_data_store::subagent_store::wake;
use desk_diagnose_core::future::phase;
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::{HashSet, VecDeque};
use std::time::Instant;

/// Drain paged candidates across a bounded set of concurrent slots so a slow
/// item in an earlier page never delays short items from later pages. Uses a
/// fixed `next_scan_at` deadline once a full sweep finishes so completing
/// in-flight work does not push back the next scan.
async fn run_bounded_sweep<S, T, F, Fut, P, PFut, K, Stop>(
    mut state: S,
    concurrency: usize,
    idle_interval: Duration,
    mut fetch_page: F,
    key_of: K,
    mut process: P,
    mut stop: Stop,
) where
    F: FnMut(S) -> Fut,
    Fut: std::future::Future<Output = (S, Vec<T>, bool)>,
    P: FnMut(T) -> PFut,
    PFut: std::future::Future<Output = String>,
    K: Fn(&T) -> String,
    Stop: FnMut() -> bool,
{
    let mut in_flight: FuturesUnordered<PFut> = FuturesUnordered::new();
    let mut active_keys: HashSet<String> = HashSet::new();
    let mut buffer: VecDeque<T> = VecDeque::new();
    let mut last_page_loaded = false;
    let mut sweep_done = false;
    let mut next_scan_at: Option<tokio::time::Instant> = None;
    while !stop() {
        while in_flight.len() < concurrency && !sweep_done && !stop() {
            if buffer.is_empty() {
                if last_page_loaded {
                    sweep_done = true;
                    break;
                }
                let (next_state, page, has_more) = fetch_page(state).await;
                state = next_state;
                last_page_loaded = !has_more;
                if page.is_empty() {
                    sweep_done = true;
                    break;
                }
                buffer.extend(page);
            }
            let Some(item) = buffer.pop_front() else {
                continue;
            };
            let key = key_of(&item);
            if !active_keys.insert(key) {
                continue;
            }
            in_flight.push(process(item));
        }
        if stop() {
            while let Some(done) = in_flight.next().await {
                active_keys.remove(&done);
            }
            break;
        }
        if in_flight.len() >= concurrency {
            if let Some(done) = in_flight.next().await {
                active_keys.remove(&done);
            }
            continue;
        }
        let deadline =
            *next_scan_at.get_or_insert_with(|| tokio::time::Instant::now() + idle_interval);
        if !in_flight.is_empty() {
            tokio::select! {
                Some(done) = in_flight.next() => {
                    active_keys.remove(&done);
                }
                () = tokio::time::sleep_until(deadline) => {
                    next_scan_at = None;
                    last_page_loaded = false;
                    sweep_done = false;
                }
            }
        } else {
            tokio::time::sleep_until(deadline).await;
            next_scan_at = None;
            last_page_loaded = false;
            sweep_done = false;
        }
    }
}

impl SignalScheduleExecutor {
    async fn cleanup_withdrawn_sources(&self, store: &SubAgentStore, cursor: &mut i64) {
        match store
            .withdrawn_scheduled_source_candidates(*cursor, BATCH_SIZE)
            .await
        {
            Ok(rows) => {
                *cursor = if rows.len() == BATCH_SIZE as usize {
                    rows.last().map_or(0, |row| row.id)
                } else {
                    0
                };
                for row in rows {
                    if let Err(error) = store
                        .close_scheduled_source(
                            &row.root_conversation_id,
                            &row.actor_id,
                            &row.device_id,
                        )
                        .await
                    {
                        log::warn!(
                            "[subagent-executor] withdrawn source {} cleanup unavailable: {}",
                            row.group_id,
                            error
                        );
                    }
                }
            }
            Err(error) => {
                *cursor = 0;
                log::warn!("[subagent-executor] withdrawn source scan unavailable: {error}");
            }
        }
    }

    pub(super) async fn run_subagent_tasks(self) {
        let store = SubAgentStore::new(self.db.clone());
        let executor = &self;
        let store_ref = &store;
        run_bounded_sweep(
            (0i64, 0i64),
            LOCAL_CONCURRENCY,
            Duration::from_secs(1),
            |(cursor, mut source_cleanup_cursor)| async move {
                if !executor.gate.is_enabled() {
                    return ((cursor, source_cleanup_cursor), Vec::new(), false);
                }
                if cursor == 0 {
                    executor
                        .cleanup_withdrawn_sources(store_ref, &mut source_cleanup_cursor)
                        .await;
                }
                match store_ref.mailbox_candidates(cursor, BATCH_SIZE).await {
                    Ok((candidates, next)) => (
                        (next.unwrap_or(0), source_cleanup_cursor),
                        candidates,
                        next.is_some(),
                    ),
                    Err(error) => {
                        log::warn!("[subagent-executor] mailbox scan unavailable: {error}");
                        ((0, source_cleanup_cursor), Vec::new(), false)
                    }
                }
            },
            |candidate: &MailboxCandidate| candidate.session.conversation_id.clone(),
            |candidate| {
                phase(move || async move {
                    let key = candidate.session.conversation_id.clone();
                    executor.process_mailbox(store_ref, candidate).await;
                    key
                })
            },
            || false,
        )
        .await;
    }

    pub(super) async fn run_subagent_waits(self) {
        let store = SubAgentStore::new(self.db.clone());
        let executor = &self;
        let store_ref = &store;
        run_bounded_sweep(
            wake::WakeCursor::default(),
            LOCAL_CONCURRENCY,
            Duration::from_secs(1),
            |mut cursor| async move {
                if !executor.gate.is_enabled() {
                    return (cursor, Vec::new(), false);
                }
                let read_db = executor.db.read();
                match phase(|| cursor.next_page(&read_db, BATCH_SIZE)).await {
                    Ok(candidates) => {
                        let has_more = !cursor.is_idle();
                        (cursor, candidates, has_more)
                    }
                    Err(error) => {
                        log::warn!("[subagent-executor] wake scan unavailable: {error}");
                        (wake::WakeCursor::default(), Vec::new(), false)
                    }
                }
            },
            |candidate: &WakeCandidate| candidate.root_conversation_id.clone(),
            |candidate| {
                phase(move || async move {
                    let key = candidate.root_conversation_id.clone();
                    executor.process_wake(store_ref, candidate).await;
                    key
                })
            },
            || false,
        )
        .await;
    }

    /// Whether the device a subagent waits for is online with its agent
    /// enabled and ready.
    async fn wait_device_ready(&self, device: &str) -> bool {
        let connections = self.connections.read().await;
        let Some(connection) = connections
            .current_oss_server(device)
            .filter(|connection| !connection.lifecycle.is_retired())
        else {
            return false;
        };
        connection
            .model
            .ai_agent_settings
            .as_ref()
            .is_some_and(|settings| settings.enabled)
            && crate::computer_use_readiness::global_computer_use_readiness_cache()
                .get_fresh(&connection.model.connection_id, jiff::Timestamp::now())
                .is_some()
    }

    async fn process_mailbox(&self, store: &SubAgentStore, candidate: MailboxCandidate) {
        let key = candidate.session.conversation_id.clone();
        if !self.subagent_backoff.is_ready(&key, Instant::now()) {
            return;
        }
        let device_ready = match &candidate.waiting_device {
            Some(device) if !device.is_empty() => self.wait_device_ready(device).await,
            Some(_) => false,
            None => false,
        };
        if !candidate.has_input && !device_ready && candidate.waiting_device.as_deref() != Some("")
        {
            return;
        }
        let succeeded = self
            .drive_subagent(SubAgentTurn::Child {
                session: candidate.session,
                device_ready,
                read_context: candidate.read_context,
            })
            .await;
        if succeeded && let Err(error) = phase(|| store.notice_after_turn(&key, false)).await {
            log::warn!("[subagent-executor] subagent {key} notice unavailable: {error}");
        }
        self.settle_subagent_attempt(&key, succeeded);
    }

    async fn process_wake(&self, store: &SubAgentStore, candidate: WakeCandidate) {
        let key = candidate.root_conversation_id.clone();
        if !self.subagent_backoff.is_ready(&key, Instant::now()) {
            return;
        }
        let session = match phase(|| {
            store.main_session(
                &candidate.root_conversation_id,
                &candidate.actor_id,
                &candidate.device_id,
            )
        })
        .await
        {
            Ok(session) if wake::should_defer(&session) => return,
            Ok(session) => session,
            Err(error) => {
                log::warn!("[subagent-executor] root {key} unavailable: {error}");
                self.settle_subagent_attempt(&key, false);
                return;
            }
        };
        let succeeded = self
            .drive_subagent(SubAgentTurn::MainWake { session })
            .await;
        self.settle_subagent_attempt(&key, succeeded);
    }

    fn settle_subagent_attempt(&self, key: &str, succeeded: bool) {
        if succeeded {
            self.subagent_backoff.record_success(key);
        } else {
            self.subagent_backoff.record_failure(key, Instant::now());
        }
    }

    /// Returns whether this attempt ended without an unresolved failure. A
    /// subagent that ran out of quota tells its main agent.
    async fn drive_subagent(&self, turn: SubAgentTurn) -> bool {
        let conversation_id = turn.session().conversation_id.clone();
        let child = matches!(turn, SubAgentTurn::Child { .. });
        let connections = self.connections.clone();
        let db = self.db.clone();
        let gate = self.gate.clone();
        match owned_task::run(phase(|| async move {
            crate::ai_agent_orchestrator::resume_subagent_turn(connections, db, &gate, turn).await
        }))
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => {
                if child
                    && matches!(
                        desk_diagnose_core::subagent::reservation::CallRejection::from_error(
                            &error
                        ),
                        Some(desk_diagnose_core::subagent::reservation::CallRejection::Budget(_))
                    )
                {
                    let store = SubAgentStore::new(self.db.clone());
                    if let Err(error) =
                        phase(|| store.notice_after_turn(&conversation_id, true)).await
                    {
                        log::warn!(
                            "[subagent-executor] subagent {conversation_id} quota notice unavailable: {error}"
                        );
                    }
                    return true;
                }
                log::warn!(
                    "[subagent-executor] turn {} deferred: {}",
                    conversation_id,
                    error.message
                );
                false
            }
            Err(error) => {
                log::warn!(
                    "[subagent-executor] turn {} interrupted: {}",
                    conversation_id,
                    error
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    #[tokio::test]
    async fn bounded_sweep_advances_past_slow_item_without_waiting_for_page() {
        let total = 69usize;
        let page_size = 32usize;
        let peak = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let short_done = Arc::new(AtomicUsize::new(0));
        let slow_started = Arc::new(Notify::new());
        let slow_release = Arc::new(Notify::new());
        let stop = Arc::new(AtomicBool::new(false));
        let slow_item = 31usize;

        let sweep = {
            let peak = peak.clone();
            let active = active.clone();
            let short_done = short_done.clone();
            let slow_started = slow_started.clone();
            let slow_release = slow_release.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                run_bounded_sweep(
                    0usize,
                    4,
                    Duration::from_millis(50),
                    move |start| async move {
                        if start >= total {
                            return (start, Vec::new(), false);
                        }
                        let end = (start + page_size).min(total);
                        (end, (start..end).collect(), end < total)
                    },
                    |item| format!("root-{item}"),
                    move |item| {
                        let peak = peak.clone();
                        let active = active.clone();
                        let short_done = short_done.clone();
                        let slow_started = slow_started.clone();
                        let slow_release = slow_release.clone();
                        async move {
                            let key = format!("root-{item}");
                            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(now, Ordering::SeqCst);
                            if item == slow_item {
                                slow_started.notify_one();
                                slow_release.notified().await;
                            } else {
                                tokio::task::yield_now().await;
                                short_done.fetch_add(1, Ordering::SeqCst);
                            }
                            active.fetch_sub(1, Ordering::SeqCst);
                            key
                        }
                    },
                    move || stop.load(Ordering::SeqCst),
                )
                .await;
            })
        };

        slow_started.notified().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while short_done.load(Ordering::SeqCst) < total - 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("short items from later pages must finish while slow item is blocked");
        assert!(peak.load(Ordering::SeqCst) <= 4);
        slow_release.notify_one();
        stop.store(true, Ordering::SeqCst);
        sweep.await.unwrap();
        assert_eq!(short_done.load(Ordering::SeqCst), total - 1);
    }
}
