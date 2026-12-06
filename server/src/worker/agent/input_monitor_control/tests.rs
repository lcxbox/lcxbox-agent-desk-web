use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use desk_agent_protocol::computer_use::ObjectKind;

use super::super::computer_use_broker::{FrontDocumentApplication, ResolvedObject};
use super::super::computer_use_writer::{WriterLeaseRequest, WriterLeaseScope};

/// Counts live monitors; fails the first `failures` starts; a closed gate
/// blocks starts until it opens.
#[derive(Clone, Default)]
struct FakeStarter {
    live: Arc<AtomicUsize>,
    starts: Arc<AtomicUsize>,
    failures: usize,
    gate: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
}

struct FakeMonitor(Arc<AtomicUsize>);

impl Drop for FakeMonitor {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl InputMonitorStarter for FakeStarter {
    type Monitor = FakeMonitor;
    fn start(&self) -> Result<FakeMonitor, String> {
        if let Some(gate) = &self.gate {
            let (open, changed) = &**gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
        }
        let attempt = self.starts.fetch_add(1, Ordering::SeqCst);
        if attempt < self.failures {
            return Err("not yet".into());
        }
        assert_eq!(
            self.live.fetch_add(1, Ordering::SeqCst),
            0,
            "one monitor at a time"
        );
        Ok(FakeMonitor(Arc::clone(&self.live)))
    }
}

fn gate() -> Arc<(Mutex<bool>, std::sync::Condvar)> {
    Arc::new((Mutex::new(false), std::sync::Condvar::new()))
}

fn open_gate(gate: &Arc<(Mutex<bool>, std::sync::Condvar)>) {
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
}

async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn after(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

fn broker() -> Arc<ComputerUseBroker> {
    Arc::new(ComputerUseBroker::new())
}

#[tokio::test(start_paused = true)]
async fn no_monitor_until_the_first_request() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let starts = Arc::clone(&starter.starts);
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_secs(60)).await;
        settle().await;
    }
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(!broker.input_ownership_flag().load(Ordering::SeqCst));
    control.shutdown().await;
}

#[tokio::test]
async fn a_request_waits_until_the_monitor_is_ready() {
    let gate = gate();
    let starter = FakeStarter {
        gate: Some(Arc::clone(&gate)),
        ..FakeStarter::default()
    };
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    let window = control.window();
    let request = tokio::spawn(async move { window.open_until(after(30)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!request.is_finished());
    assert!(!broker.input_ownership_flag().load(Ordering::SeqCst));

    open_gate(&gate);
    assert_eq!(request.await.unwrap(), Ok(()));
    assert!(broker.input_ownership_flag().load(Ordering::SeqCst));
    control.shutdown().await;
    assert!(!broker.input_ownership_flag().load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn the_window_stops_at_its_deadline() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    control.window().open_until(after(30)).await.unwrap();
    tokio::time::sleep(Duration::from_secs(29)).await;
    settle().await;
    assert_eq!(live.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    settle().await;
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert!(!broker.input_ownership_flag().load(Ordering::SeqCst));
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_later_request_extends_and_an_earlier_one_does_not_shorten() {
    for order in [[10, 30], [30, 10]] {
        let starter = FakeStarter::default();
        let live = Arc::clone(&starter.live);
        let control = InputMonitorControl::spawn(starter, broker(), true);
        let window = control.window();
        let start = Instant::now();
        for seconds in order {
            window
                .open_until(start + Duration::from_secs(seconds))
                .await
                .unwrap();
        }
        tokio::time::sleep_until(start + Duration::from_secs(11)).await;
        settle().await;
        assert_eq!(live.load(Ordering::SeqCst), 1, "{order:?}");
        tokio::time::sleep_until(start + Duration::from_secs(31)).await;
        settle().await;
        assert_eq!(live.load(Ordering::SeqCst), 0, "{order:?}");
        control.shutdown().await;
    }
}

#[tokio::test]
async fn concurrent_requests_share_one_start() {
    let gate = gate();
    let starter = FakeStarter {
        gate: Some(Arc::clone(&gate)),
        ..FakeStarter::default()
    };
    let starts = Arc::clone(&starter.starts);
    let control = InputMonitorControl::spawn(starter, broker(), true);
    let first = control.window();
    let second = control.window();
    let first = tokio::spawn(async move { first.open_until(after(30)).await });
    let second = tokio::spawn(async move { second.open_until(after(60)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    open_gate(&gate);
    assert_eq!(first.await.unwrap(), Ok(()));
    assert_eq!(second.await.unwrap(), Ok(()));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_fails_the_request_and_is_not_retried() {
    let starter = FakeStarter {
        failures: 1,
        ..FakeStarter::default()
    };
    let live = Arc::clone(&starter.live);
    let starts = Arc::clone(&starter.starts);
    let control = InputMonitorControl::spawn(starter, broker(), true);
    let window = control.window();
    assert_eq!(
        window.open_until(after(3600)).await,
        Err("not yet".to_string())
    );
    tokio::time::sleep(Duration::from_secs(600)).await;
    settle().await;
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(live.load(Ordering::SeqCst), 0);

    assert_eq!(window.open_until(after(30)).await, Ok(()));
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(live.load(Ordering::SeqCst), 1);
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn policy_off_stops_the_monitor_and_rejects_requests() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let starts = Arc::clone(&starter.starts);
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    let window = control.window();
    window.open_until(after(3600)).await.unwrap();
    assert_eq!(live.load(Ordering::SeqCst), 1);

    window.set_allowed(false);
    settle().await;
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert!(!broker.input_ownership_flag().load(Ordering::SeqCst));
    assert!(window.open_until(after(3600)).await.is_err());
    assert!(!window.extend(after(3600)));
    settle().await;
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(live.load(Ordering::SeqCst), 0);

    window.set_allowed(true);
    assert_eq!(window.open_until(after(30)).await, Ok(()));
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_dead_monitor_is_restarted_by_the_next_request() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let starts = Arc::clone(&starter.starts);
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    let window = control.window();
    window.open_until(after(3600)).await.unwrap();
    // The hook thread exited or the tap was disabled by the system.
    broker.set_input_ownership_ready(false);
    assert!(!window.extend(after(3600)));
    window.open_until(after(3600)).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert!(broker.input_ownership_flag().load(Ordering::SeqCst));
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_running_window_is_extended_by_each_action() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let broker = broker();
    let control = InputMonitorControl::spawn(starter, Arc::clone(&broker), true);
    let window = control.window();
    let deadline = after(30);
    window.open_until(deadline).await.unwrap();

    tokio::time::sleep_until(deadline - Duration::from_secs(1)).await;
    assert!(
        window.extend(deadline + Duration::from_secs(30)),
        "a running window is extended without waiting"
    );
    let incarnation = broker.activate_session_for_tests();
    broker
        .acquire_writer_lease(WriterLeaseRequest {
            scope: WriterLeaseScope::InteractiveSession,
            work_id: "work".into(),
            action_request_id: "action".into(),
            execution_generation: "generation".into(),
            interactive_session_incarnation: incarnation,
            approved_actor_id: "actor".into(),
            expires_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(31),
        })
        .unwrap();
    tokio::time::sleep_until(deadline + Duration::from_secs(5)).await;
    settle().await;
    assert_eq!(live.load(Ordering::SeqCst), 1);
    assert!(broker.require_writer_lease("generation").is_ok());
    // A person still preempts the interactive writer inside the window.
    broker.note_external_input();
    assert!(broker.require_writer_lease("generation").is_err());
    control.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn window_start_invalidates_references_taken_before_it() {
    let broker = broker();
    let range = broker.issue_ref_for_tests(
        ObjectKind::Range,
        ResolvedObject::Range {
            document_url_hash: "document".into(),
            address: "Sheet1!A1".into(),
        },
    );
    let placeholder = broker.issue_ref_for_tests(
        ObjectKind::Range,
        ResolvedObject::FrontDocument {
            application: FrontDocumentApplication::Numbers,
        },
    );
    let epoch = broker.human_input_epoch();
    let control = InputMonitorControl::spawn(FakeStarter::default(), Arc::clone(&broker), true);
    control.window().open_until(after(30)).await.unwrap();
    assert_eq!(broker.human_input_epoch(), epoch + 1);
    assert!(broker.resolve_ref(&range).is_err());
    // The unread placeholder is still stored: only a read may bind it.
    assert!(
        broker
            .resolve_ref(&placeholder)
            .unwrap_err()
            .message
            .contains("read this document")
    );

    let later = broker.issue_ref_for_tests(
        ObjectKind::Range,
        ResolvedObject::Range {
            document_url_hash: "document".into(),
            address: "Sheet1!A2".into(),
        },
    );
    // A request while the monitor runs does not invalidate anything.
    control.window().open_until(after(60)).await.unwrap();
    assert!(broker.resolve_ref(&later).is_ok());
    control.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_the_monitor_without_waiting_for_window_clones() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let control = InputMonitorControl::spawn(starter, broker(), true);
    let window = control.window();
    window.open_until(after(3600)).await.unwrap();
    assert_eq!(live.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(10), control.shutdown())
        .await
        .expect("shutdown does not wait for window clones");
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert!(window.open_until(after(3600)).await.is_err());
}

#[tokio::test]
async fn dropping_the_handle_stops_the_monitor() {
    let starter = FakeStarter::default();
    let live = Arc::clone(&starter.live);
    let control = InputMonitorControl::spawn(starter, broker(), true);
    let window = control.window();
    window.open_until(after(3600)).await.unwrap();
    assert_eq!(live.load(Ordering::SeqCst), 1);
    drop(control);
    settle().await;
    assert_eq!(live.load(Ordering::SeqCst), 0);
    drop(window);
}

#[test]
fn deadline_from_expiry() {
    let now = jiff::Timestamp::from_second(1_000_000).unwrap();
    let instant = Instant::now();
    assert_eq!(
        super::deadline_from_expiry(now + jiff::SignedDuration::from_secs(90), now, instant),
        instant + Duration::from_secs(90)
    );
    assert_eq!(
        super::deadline_from_expiry(now - jiff::SignedDuration::from_secs(90), now, instant),
        instant
    );
}
