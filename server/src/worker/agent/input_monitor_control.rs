//! Runs the Computer Use input-ownership monitor only while Computer Use is
//! being used.
//!
//! The monitor is a global keyboard and mouse hook on Windows and an event tap
//! on macOS: it sees every key press. It exists so that interactive Computer
//! Use writers yield to a person using the desktop, and so that generic UI and
//! raw input notice a person's input before they act. It runs only inside an
//! input window: an approved read or action that depends on it opens or
//! extends the window up to the expiry its dispatch carries, and the window
//! closes on its own once the latest expiry has passed. Turning the policy off
//! or shutting the worker down stops it at once.
//!
//! One task owns the monitor, so starts and stops never interleave, and both
//! run on the blocking pool: a Windows start waits up to five seconds for the
//! hook thread and a stop joins it. A failed start is reported to the request
//! that asked for it and is not retried until the next request.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use log::{info, warn};
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

use super::computer_use_broker::ComputerUseBroker;

/// Starts the platform monitor. A started monitor stops when dropped.
pub(crate) trait InputMonitorStarter: Send + Sync + 'static {
    type Monitor: Send + 'static;
    fn start(&self) -> Result<Self::Monitor, String>;
}

#[derive(Clone, Copy, Debug)]
struct Target {
    /// The local policy has a capability that uses the monitor.
    allowed: bool,
    /// The latest expiry of every window request so far.
    deadline: Option<Instant>,
    /// Bumped by every request that waits for the start outcome.
    seq: u64,
}

#[derive(Clone, Debug)]
struct Report {
    seq: u64,
    result: Result<(), String>,
}

/// Convert an absolute expiry from a dispatch into a monotonic deadline. An
/// expiry in the past is due immediately.
pub(crate) fn deadline_from_expiry(
    expires_at: jiff::Timestamp,
    now: jiff::Timestamp,
    now_instant: Instant,
) -> Instant {
    let remaining = expires_at.duration_since(now);
    if remaining.is_negative() {
        return now_instant;
    }
    now_instant + remaining.unsigned_abs()
}

/// Cloneable handle that opens and extends the input window.
#[derive(Clone)]
pub(crate) struct InputWindow {
    target: watch::Sender<Target>,
    reports: watch::Receiver<Report>,
    ready: Arc<AtomicBool>,
}

impl InputWindow {
    /// Extend the window to at least `deadline` without waiting. Returns
    /// whether the monitor is running and ready right now.
    pub(crate) fn extend(&self, deadline: Instant) -> bool {
        self.target.send_if_modified(|target| {
            if target.allowed && target.deadline.is_none_or(|current| current < deadline) {
                target.deadline = Some(deadline);
                true
            } else {
                false
            }
        });
        self.ready.load(Ordering::SeqCst)
    }

    /// Extend the window to at least `deadline` and wait until the monitor
    /// runs, or report why it cannot. Concurrent requests share one start.
    pub(crate) async fn open_until(&self, deadline: Instant) -> Result<(), String> {
        let mut seq = None;
        self.target.send_if_modified(|target| {
            if !target.allowed {
                return false;
            }
            if target.deadline.is_none_or(|current| current < deadline) {
                target.deadline = Some(deadline);
            }
            target.seq += 1;
            seq = Some(target.seq);
            true
        });
        let Some(seq) = seq else {
            return Err("Computer Use input monitoring is turned off in local settings".into());
        };
        let mut reports = self.reports.clone();
        let report = reports
            .wait_for(|report| report.seq >= seq)
            .await
            .map_err(|_| "the Computer Use input monitor has stopped".to_string())?;
        report.result.clone()
    }

    /// Apply the local policy: whether any capability uses the monitor.
    pub(crate) fn set_allowed(&self, allowed: bool) {
        self.target.send_if_modified(|target| {
            let changed = target.allowed != allowed;
            target.allowed = allowed;
            changed
        });
    }
}

/// Handle to the control task. Dropping it without `shutdown` also stops the
/// monitor, without waiting.
pub(crate) struct InputMonitorControl {
    window: InputWindow,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl InputMonitorControl {
    /// Start controlling the monitor; `allowed` is the current policy's need.
    /// Nothing is installed until a request opens a window.
    pub(crate) fn spawn<S: InputMonitorStarter>(
        starter: S,
        broker: Arc<ComputerUseBroker>,
        allowed: bool,
    ) -> Self {
        let (target, target_rx) = watch::channel(Target {
            allowed,
            deadline: None,
            seq: 0,
        });
        let (report_tx, reports) = watch::channel(Report {
            seq: 0,
            result: Ok(()),
        });
        let (stop, stop_rx) = oneshot::channel();
        let window = InputWindow {
            target,
            reports,
            ready: broker.input_ownership_flag(),
        };
        let task = tokio::spawn(run(starter, broker, target_rx, report_tx, stop_rx));
        Self { window, stop, task }
    }

    /// The handle requests and the policy applier use.
    pub(crate) fn window(&self) -> InputWindow {
        self.window.clone()
    }

    /// Stop the monitor and wait until it is gone, so a replacement worker in
    /// the same process can install its own. Clones of the window may still
    /// be alive, so this uses its own signal rather than waiting for them.
    pub(crate) async fn shutdown(self) {
        let Self { stop, task, .. } = self;
        let _ = stop.send(());
        let _ = task.await;
    }
}

async fn run<S: InputMonitorStarter>(
    starter: S,
    broker: Arc<ComputerUseBroker>,
    mut target: watch::Receiver<Target>,
    reports: watch::Sender<Report>,
    mut stop: oneshot::Receiver<()>,
) {
    let starter = Arc::new(starter);
    let ready = broker.input_ownership_flag();
    let mut monitor: Option<S::Monitor> = None;
    let mut handled = 0;
    loop {
        let current = *target.borrow_and_update();
        let open = current.allowed
            && current
                .deadline
                .is_some_and(|deadline| deadline > Instant::now());
        if !open && let Some(stopping) = monitor.take() {
            stop_monitor(&broker, stopping).await;
        }
        if current.seq != handled {
            let result = if !current.allowed {
                Err("Computer Use input monitoring is turned off in local settings".into())
            } else if !open {
                Err("the Computer Use authorization expired before input monitoring started".into())
            } else if monitor.is_some() && ready.load(Ordering::SeqCst) {
                Ok(())
            } else {
                // A monitor whose hook or tap died is replaced.
                if let Some(stopping) = monitor.take() {
                    stop_monitor(&broker, stopping).await;
                }
                let starting = Arc::clone(&starter);
                match tokio::task::spawn_blocking(move || starting.start()).await {
                    Ok(Ok(started)) => {
                        // Input before this point went unobserved.
                        broker.note_monitor_started();
                        broker.set_input_ownership_ready(true);
                        monitor = Some(started);
                        info!("Computer Use input ownership monitor started");
                        Ok(())
                    }
                    Ok(Err(error)) => {
                        warn!("Computer Use input ownership monitor is unavailable: {error}");
                        Err(error)
                    }
                    Err(error) => {
                        warn!("Computer Use input ownership monitor start failed: {error}");
                        Err(format!("the input monitor start failed: {error}"))
                    }
                }
            };
            handled = current.seq;
            reports.send_replace(Report {
                seq: current.seq,
                result,
            });
            continue;
        }

        let deadline = current.deadline.filter(|_| monitor.is_some());
        tokio::select! {
            // A sent stop or a dropped handle both end the task.
            _ = &mut stop => break,
            changed = target.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = sleep_until_some(deadline), if deadline.is_some() => {}
        }
    }
    if let Some(stopping) = monitor.take() {
        stop_monitor(&broker, stopping).await;
    }
}

async fn sleep_until_some(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    }
}

async fn stop_monitor<M: Send + 'static>(broker: &ComputerUseBroker, monitor: M) {
    broker.set_input_ownership_ready(false);
    let _ = tokio::task::spawn_blocking(move || drop(monitor)).await;
    info!("Computer Use input ownership monitor stopped");
}

/// The real monitor of this platform.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) struct PlatformInputMonitor {
    broker: Arc<ComputerUseBroker>,
}

#[cfg(any(windows, target_os = "macos"))]
impl PlatformInputMonitor {
    pub(crate) fn new(broker: &Arc<ComputerUseBroker>) -> Self {
        Self {
            broker: Arc::clone(broker),
        }
    }
}

#[cfg(windows)]
impl InputMonitorStarter for PlatformInputMonitor {
    type Monitor = super::windows_input_ownership::WindowsInputOwnershipMonitor;
    fn start(&self) -> Result<Self::Monitor, String> {
        super::windows_input_ownership::WindowsInputOwnershipMonitor::start(&self.broker)
    }
}

#[cfg(target_os = "macos")]
impl InputMonitorStarter for PlatformInputMonitor {
    type Monitor = super::macos_input_ownership::MacosInputOwnershipMonitor;
    fn start(&self) -> Result<Self::Monitor, String> {
        super::macos_input_ownership::MacosInputOwnershipMonitor::start(&self.broker)
    }
}

#[cfg(test)]
mod tests;
