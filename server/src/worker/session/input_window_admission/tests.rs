use super::*;
use std::sync::Condvar;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use desk_agent_protocol::computer_use::*;

use crate::worker::agent::computer_use_broker::ComputerUseBroker;
use crate::worker::agent::input_monitor_control::{InputMonitorControl, InputMonitorStarter};

/// A monitor start that blocks until the gate opens, then fails or succeeds.
struct GatedStarter {
    gate: Arc<(Mutex<bool>, Condvar)>,
    fail: bool,
}

impl InputMonitorStarter for GatedStarter {
    type Monitor = ();
    fn start(&self) -> Result<(), String> {
        let (open, changed) = &*self.gate;
        let mut open = open.lock().unwrap();
        while !*open {
            open = changed.wait(open).unwrap();
        }
        if self.fail {
            Err("tap refused".into())
        } else {
            Ok(())
        }
    }
}

fn control(fail: bool) -> (InputMonitorControl, Arc<(Mutex<bool>, Condvar)>) {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let control = InputMonitorControl::spawn(
        GatedStarter {
            gate: Arc::clone(&gate),
            fail,
        },
        Arc::new(ComputerUseBroker::new()),
        true,
    );
    (control, gate)
}

fn open_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
}

fn plan(expires_in: jiff::SignedDuration) -> SealedComputerActionPlan {
    let application = ObjectRef {
        token: "app".into(),
        snapshot_id: "native".into(),
        object_kind: ObjectKind::Application,
        expires_at: String::new(),
    };
    SealedComputerActionPlan {
        schema_version: COMPUTER_USE_SCHEMA_VERSION,
        work_id: "work".into(),
        action_request_id: "action".into(),
        execution_generation: "generation".into(),
        device_id: "device".into(),
        interactive_session_incarnation: "session".into(),
        adapter: ComputerUseAdapterRef {
            kind: ComputerUseAdapterKind::WindowsUia,
            version: "uia/v1".into(),
        },
        approval_id: "approval".into(),
        approved_actor_id: "actor".into(),
        draft_hash: "a".repeat(64),
        expires_at: desk_utils::datetime::rfc3339(jiff::Timestamp::now() + expires_in),
        timeout_ms: 1000,
        actions: vec![ComputerActionStep {
            target: ObjectRef {
                token: "button".into(),
                object_kind: ObjectKind::UiElement,
                ..application.clone()
            },
            action: ComputerActionKind::UiInApplication {
                application,
                action: UiSemanticAction::Invoke,
            },
            before_summary: "before".into(),
            after_intent: "after".into(),
            verification: "verify".into(),
        }],
        turn_scope: None,
    }
}

fn cancel(plan: &SealedComputerActionPlan) -> ComputerActionCancel {
    ComputerActionCancel {
        work_id: plan.work_id.clone(),
        action_request_id: plan.action_request_id.clone(),
        execution_generation: plan.execution_generation.clone(),
        reason: "the owner stopped the action".into(),
    }
}

/// Park `plan` and return a receiver that fires when it is requeued.
fn park(
    waits: &mut ColdStartWaits,
    plan: &SealedComputerActionPlan,
    need: InputMonitorNeed,
    window: InputWindow,
) -> tokio::sync::oneshot::Receiver<()> {
    let (requeued, receiver) = tokio::sync::oneshot::channel();
    waits.begin(plan, need, window, move || {
        let _ = requeued.send(());
    });
    receiver
}

/// The order the worker loop applies on a plan that re-entered.
fn admit_and_preflight(
    waits: &mut ColdStartWaits,
    plan: &SealedComputerActionPlan,
    preflights: &AtomicUsize,
) -> Result<(), String> {
    waits
        .finish(plan)
        .expect("the plan was parked")
        .and_then(|()| admit_unexpired(plan, jiff::Timestamp::now()))
        .map(|()| {
            preflights.fetch_add(1, Ordering::SeqCst);
        })
}

#[tokio::test]
async fn a_cancel_while_waiting_prevents_the_action() {
    let (control, gate) = control(false);
    let plan = plan(jiff::SignedDuration::from_secs(30));
    let mut waits = ColdStartWaits::default();
    let requeued = park(
        &mut waits,
        &plan,
        InputMonitorNeed::Required,
        control.window(),
    );

    // A cancel under any other key does not match the parked action.
    for other in [
        ComputerActionCancel {
            work_id: "other".into(),
            ..cancel(&plan)
        },
        ComputerActionCancel {
            action_request_id: "other".into(),
            ..cancel(&plan)
        },
        ComputerActionCancel {
            execution_generation: "other".into(),
            ..cancel(&plan)
        },
    ] {
        assert!(!waits.cancel(&other, "actor"));
    }
    assert!(!waits.cancel(&cancel(&plan), "another actor"));
    assert!(waits.cancel(&cancel(&plan), "actor"));

    open_gate(&gate);
    requeued.await.unwrap();
    let preflights = AtomicUsize::new(0);
    assert_eq!(
        admit_and_preflight(&mut waits, &plan, &preflights),
        Err("the action was cancelled before it started".into())
    );
    assert_eq!(preflights.load(Ordering::SeqCst), 0);
    assert!(waits.finish(&plan).is_none(), "the wait is gone");
    control.shutdown().await;
}

#[tokio::test]
async fn a_plan_requeued_before_its_start_finishes_is_not_admitted_twice() {
    let (control, gate) = control(false);
    let plan = plan(jiff::SignedDuration::from_secs(30));
    let mut waits = ColdStartWaits::default();
    let requeued = park(
        &mut waits,
        &plan,
        InputMonitorNeed::Required,
        control.window(),
    );
    assert!(waits.finish(&plan).unwrap().is_err());
    open_gate(&gate);
    requeued.await.unwrap();
    let preflights = AtomicUsize::new(0);
    assert_eq!(admit_and_preflight(&mut waits, &plan, &preflights), Ok(()));
    assert_eq!(preflights.load(Ordering::SeqCst), 1);
    control.shutdown().await;
}

#[tokio::test]
async fn a_required_action_fails_when_the_monitor_cannot_start() {
    let (control, gate) = control(true);
    open_gate(&gate);
    let plan = plan(jiff::SignedDuration::from_secs(30));
    let mut waits = ColdStartWaits::default();
    park(
        &mut waits,
        &plan,
        InputMonitorNeed::Required,
        control.window(),
    )
    .await
    .unwrap();
    let preflights = AtomicUsize::new(0);
    let error = admit_and_preflight(&mut waits, &plan, &preflights).unwrap_err();
    assert!(
        error.contains("the local input monitor could not start") && error.contains("tap refused"),
        "{error}"
    );
    assert_eq!(preflights.load(Ordering::SeqCst), 0);

    // An interactive writer that only yields through the monitor continues.
    park(
        &mut waits,
        &plan,
        InputMonitorNeed::BestEffort,
        control.window(),
    )
    .await
    .unwrap();
    assert_eq!(admit_and_preflight(&mut waits, &plan, &preflights), Ok(()));
    assert_eq!(preflights.load(Ordering::SeqCst), 1);
    control.shutdown().await;
}

#[tokio::test]
async fn waiting_for_a_blocked_start_stays_pending() {
    let (control, gate) = control(false);
    let window = control.window();
    let mut waiting = Box::pin(await_input_window_for_plan(
        &window,
        Instant::now() + Duration::from_secs(30),
        InputMonitorNeed::Required,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut waiting)
            .await
            .is_err()
    );
    open_gate(&gate);
    assert_eq!(waiting.await, Ok(()));
    control.shutdown().await;
}

#[tokio::test]
async fn an_action_that_expires_while_queued_opens_no_file() {
    let preflights = AtomicUsize::new(0);

    // Cold start: the plan expires while its monitor start is blocked.
    let (control, gate) = control(false);
    let queued = plan(jiff::SignedDuration::from_millis(200));
    let mut waits = ColdStartWaits::default();
    let requeued = park(
        &mut waits,
        &queued,
        InputMonitorNeed::BestEffort,
        control.window(),
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    open_gate(&gate);
    requeued.await.unwrap();
    assert_eq!(
        admit_and_preflight(&mut waits, &queued, &preflights),
        Err("the Computer Use authorization expired before the action started".into())
    );

    // Synchronous path: a plan that arrives expired.
    let expired = plan(jiff::SignedDuration::from_secs(-1));
    assert!(admit_unexpired(&expired, jiff::Timestamp::now()).is_err());
    let malformed = SealedComputerActionPlan {
        expires_at: "not a timestamp".into(),
        ..expired
    };
    assert!(admit_unexpired(&malformed, jiff::Timestamp::now()).is_err());
    assert_eq!(preflights.load(Ordering::SeqCst), 0);
    assert!(
        admit_unexpired(
            &plan(jiff::SignedDuration::from_secs(30)),
            jiff::Timestamp::now()
        )
        .is_ok()
    );
    control.shutdown().await;
}

/// Returns the production worker answer to a plan requeued after the device locked.
pub(crate) async fn lock_parked_plan(
    payload: desk_ipc_protocol::message::ComputerActionPlanPayload,
) -> desk_ipc_protocol::message::WorkerToService {
    use desk_ipc_protocol::message::ServiceToWorker;
    let (control, gate) = control(false);
    let mut waits = ColdStartWaits::default();
    let plan = payload.plan.clone();
    let (requeue_tx, mut requeue_rx) = tokio::sync::mpsc::unbounded_channel();
    let locked = std::sync::atomic::AtomicBool::new(false);
    let need = crate::worker::agent::computer_use_writer::plan_input_monitor_need(&plan);
    assert_ne!(need, InputMonitorNeed::None);
    waits.begin(&plan, need, control.window(), move || {
        requeue_tx
            .send(ServiceToWorker::ComputerActionPlan(payload))
            .unwrap();
    });
    locked.store(true, Ordering::Release);
    open_gate(&gate);
    let message = requeue_rx.recv().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if super::super::runtime::remote_access_blocks(&locked, &message) {
        super::super::runtime::reject_locked_central_request(&tx, &message, &mut waits);
    } else {
        panic!("a locked, requeued plan reached preflight");
    }
    let answer = rx
        .try_recv()
        .expect("a locked plan must answer its dispatch");
    assert!(rx.try_recv().is_err());
    assert!(waits.finish(&plan).is_none());
    control.shutdown().await;
    answer
}

#[tokio::test]
async fn invalid_action_replies_in_order_without_starting_or_requeueing() {
    use super::super::{QuotaClient, Settings, SharedSettings, computer_action::Dispatch};
    use desk_ipc_protocol::message::{ComputerActionPlanPayload, WorkerToService};
    let mut plan = plan(jiff::SignedDuration::from_secs(30));
    plan.actions.clear();
    let (writer_tx, mut writer_rx) = tokio::sync::mpsc::unbounded_channel();
    let (action_requeue_tx, mut requeue_rx) = tokio::sync::mpsc::unbounded_channel();
    Dispatch {
        computer_use_broker: &Arc::new(ComputerUseBroker::new()),
        shared_settings: &Arc::new(SharedSettings::from(Settings::default())),
        worker_data_dir: None,
        file_recovery_quota: &QuotaClient::new(writer_tx.clone()),
        writer_tx: &writer_tx,
        action_requeue_tx: &action_requeue_tx,
        cold_start_waits: &mut ColdStartWaits::default(),
    }
    .start(ComputerActionPlanPayload {
        ui_readback: crate::model::settings::DEFAULT_UI_READBACK,
        request_id: "invalid".into(),
        connection_id: None,
        plan,
        file_recovery: None,
        turn_authority: None,
    })
    .await;
    let WorkerToService::ComputerActionStarted(start) = writer_rx.try_recv().unwrap() else {
        panic!("expected the admission result first");
    };
    assert_eq!(start.request_id, "invalid");
    assert!(!start.started.executor_accepted);
    assert_eq!(
        start.started.disposition,
        ComputerActionStartDisposition::DefinitelyNotStarted
    );
    let WorkerToService::ComputerActionCompleted(end) = writer_rx.try_recv().unwrap() else {
        panic!("expected the completion second");
    };
    assert_eq!(end.request_id, start.request_id);
    assert_eq!(
        end.completed.result,
        ComputerActionResultClass::DefinitelyNotStarted
    );
    assert!(writer_rx.try_recv().is_err());
    assert!(requeue_rx.try_recv().is_err());
}

#[tokio::test]
async fn cold_start_requeues_the_dispatched_ui_readback_snapshot() {
    use super::super::{QuotaClient, Settings, SharedSettings, computer_action::Dispatch};
    use desk_ipc_protocol::message::{
        ComputerActionPlanPayload, ServiceToWorker, UiReadbackTuning,
    };
    let (control, gate) = control(false);
    let broker = Arc::new(ComputerUseBroker::new());
    broker.install_input_window(Some(control.window()));
    let mut plan = plan(jiff::SignedDuration::from_secs(30));
    plan.actions[0].target.expires_at = plan.expires_at.clone();
    plan.validate().unwrap();
    let ui_readback = UiReadbackTuning {
        initial_delay_ms: 100,
        retries: 1,
        batch_budget_ms: 240,
    };
    let (writer_tx, mut writer_rx) = tokio::sync::mpsc::unbounded_channel();
    let (action_requeue_tx, mut requeue_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut waits = ColdStartWaits::default();
    Dispatch {
        computer_use_broker: &broker,
        shared_settings: &Arc::new(SharedSettings::from(Settings::default())),
        worker_data_dir: None,
        file_recovery_quota: &QuotaClient::new(writer_tx.clone()),
        writer_tx: &writer_tx,
        action_requeue_tx: &action_requeue_tx,
        cold_start_waits: &mut waits,
    }
    .start(ComputerActionPlanPayload {
        request_id: "queued".into(),
        connection_id: None,
        plan: plan.clone(),
        ui_readback,
        file_recovery: None,
        turn_authority: None,
    })
    .await;
    open_gate(&gate);
    assert!(writer_rx.try_recv().is_err());
    let Some(Some(ServiceToWorker::ComputerActionPlan(payload))) =
        tokio::time::timeout(Duration::from_secs(5), requeue_rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected the queued UI action")
    };
    assert_eq!(payload.ui_readback, ui_readback);
    assert_eq!(payload.plan, plan);
    assert_eq!(waits.finish(&plan), Some(Ok(())));
    control.shutdown().await;
}
