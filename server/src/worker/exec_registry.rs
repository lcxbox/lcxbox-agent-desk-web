//! The worker's handles on the commands it is currently running.
//!
//! A cancel arrives as a message on the IPC loop, long after the execution it
//! names was handed to a task of its own. The registry is what connects the two:
//! it maps a generation to the stop switch of the execution running under it.
//!
//! # Only the living are here
//!
//! An entry exists for exactly as long as its command is running. This is
//! deliberately *not* a record of what ran — the durable ledger is that, and it
//! outlives the process. Asking the registry about a finished execution correctly
//! finds nothing, which is why a cancel that finds no entry is answered from the
//! ledger rather than treated as an error: the command was very likely just
//! finishing as the cancel arrived.
//!
//! # Registration precedes the run
//!
//! The entry goes in before the execution starts, not once it is up. A cancel
//! that arrives during startup would otherwise find nothing and be reported as
//! "unknown", and the command it meant to stop would run on unimpeded.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::desktop_interrupt::DesktopFence;
use crate::worker::exec::ExecCancel;
use desk_agent_protocol::desktop_assistance::DesktopActionBinding;

struct Running {
    desktop: Option<DesktopActionBinding>,
    cancel: ExecCancel,
}
use crate::worker::exec_output::ExecOutputBuffer;
use desk_agent_protocol::exec_lifecycle::ExecOutputTail;
use desk_agent_protocol::exec_pty::{PtyCloseReason, PtyInputFrame, PtyResizeFrame};
use portable_pty::{MasterPty, PtySize};

/// The stop switches of every command this worker currently has running.
#[derive(Clone, Default)]
pub struct ExecRegistry {
    running: Arc<Mutex<HashMap<String, Running>>>,
    pty: Arc<Mutex<HashMap<String, PtyControl>>>,
    /// The readable output of each running background execution.
    outputs: Arc<Mutex<HashMap<String, Arc<ExecOutputBuffer>>>>,
    /// Woken whenever an execution deregisters.
    deregistered: Arc<tokio::sync::Notify>,
}

enum PtyIoOp {
    Input(Vec<u8>),
    Resize(PtySize),
}

struct PtyControl {
    stream_id: String,
    session_target_id: String,
    registration_generation: u64,
    worker_incarnation: u64,
    next_sequence: u64,
    input_frames: u64,
    input_bytes: u64,
    stop_reason: Option<PtyCloseReason>,
    io_tx: Option<std::sync::mpsc::SyncSender<PtyIoOp>>,
    io_cancel: Arc<AtomicBool>,
}

impl Drop for PtyControl {
    fn drop(&mut self) {
        self.io_cancel.store(true, Ordering::Release);
        self.io_tx.take();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PtyInputStats {
    pub frames: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyControlFailure {
    pub reason: PtyCloseReason,
    pub message: String,
}

#[derive(Debug)]
pub enum PtyControlCommand {
    Input(PtyInputFrame),
    Resize(PtyResizeFrame),
}

pub const PTY_CONTROL_QUEUE_CAP: usize = 32;

impl PtyControlFailure {
    fn new(reason: PtyCloseReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PtyControlFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Removes its entry when dropped, so an execution cannot be left registered by
/// any exit path — including a panic in the command's own task.
pub struct ExecRegistration {
    registry: ExecRegistry,
    generation: String,
}

impl Drop for ExecRegistration {
    fn drop(&mut self) {
        self.registry
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.generation);
        self.registry
            .pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.generation);
        self.registry
            .outputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.generation);
        self.registry.deregistered.notify_waiters();
    }
}

/// Stops every running execution when dropped: the worker's run loop holds
/// one, so a loop that is aborted rather than shut down (an in-process worker
/// being replaced) still reclaims what it started.
pub struct StopExecutionsOnDrop(ExecRegistry);

impl Drop for StopExecutionsOnDrop {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}

impl ExecRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// One ordered blocking lane per worker. PTY writes and ioctls may block and
    /// must not run on the async IPC loop, while spawning one task per frame
    /// would reorder frames. The bounded queue also gives input floods a hard
    /// memory ceiling.
    pub fn spawn_pty_control_lane(
        &self,
    ) -> (
        tokio::sync::mpsc::Sender<PtyControlCommand>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PTY_CONTROL_QUEUE_CAP);
        let registry = self.clone();
        let task = tokio::task::spawn_blocking(move || {
            while let Some(command) = rx.blocking_recv() {
                let (generation, stream_id, sequence, input_bytes, result) = match command {
                    PtyControlCommand::Input(frame) => {
                        let generation = frame.execution_generation.clone();
                        let stream_id = frame.stream_id.clone();
                        let sequence = frame.sequence;
                        let input_bytes = frame.data.len();
                        let result = registry.write_pty_input(frame);
                        (generation, stream_id, sequence, input_bytes, result)
                    }
                    PtyControlCommand::Resize(frame) => {
                        let generation = frame.execution_generation.clone();
                        let stream_id = frame.stream_id.clone();
                        let sequence = frame.sequence;
                        let result = registry.resize_pty(frame);
                        (generation, stream_id, sequence, 0, result)
                    }
                };
                if let Err(failure) = result {
                    log::warn!(
                        "PTY control frame rejected generation={} stream={} sequence={} input_bytes={} reason={:?} error={}",
                        generation,
                        stream_id,
                        sequence,
                        input_bytes,
                        failure.reason,
                        failure
                    );
                    registry.stop_pty(&generation, failure.reason);
                }
            }
        });
        (tx, task)
    }

    /// Register `generation` as running and hand back its stop switch.
    ///
    /// The registration must be held for as long as the execution runs; dropping
    /// it deregisters. Re-registering a generation replaces the previous switch,
    /// which cannot happen in practice — the ledger refuses a second dispatch of
    /// one generation before it ever reaches the worker.
    pub fn register(&self, generation: &str) -> (ExecCancel, ExecRegistration) {
        self.register_desktop(generation, None)
    }

    pub(crate) fn register_desktop(
        &self,
        generation: &str,
        desktop: Option<DesktopActionBinding>,
    ) -> (ExecCancel, ExecRegistration) {
        let cancel = ExecCancel::new();
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                generation.to_string(),
                Running {
                    desktop,
                    cancel: cancel.clone(),
                },
            );
        (
            cancel,
            ExecRegistration {
                registry: self.clone(),
                generation: generation.to_string(),
            },
        )
    }

    /// Make the output of the execution registered under `generation` readable
    /// while it runs; it is forgotten with the registration.
    pub(crate) fn attach_output(&self, generation: &str, output: Arc<ExecOutputBuffer>) {
        self.outputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(generation.to_string(), output);
    }

    /// The redacted recent output of the execution running under `generation`,
    /// or `None` when none is running here.
    pub fn read_output(&self, generation: &str, max_bytes: u32) -> Option<ExecOutputTail> {
        let output = self
            .outputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(generation)
            .cloned()?;
        let max_bytes = max_bytes.min(desk_agent_protocol::exec_lifecycle::MAX_READ_OUTPUT_BYTES);
        Some(output.tail(max_bytes as usize))
    }

    /// A guard that stops every running execution when dropped.
    pub fn stop_on_drop(&self) -> StopExecutionsOnDrop {
        StopExecutionsOnDrop(self.clone())
    }

    /// Wait until no execution is registered, at most `limit`. Returns
    /// whether that happened.
    pub async fn wait_idle(&self, limit: std::time::Duration) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                let deregistered = self.deregistered.notified();
                tokio::pin!(deregistered);
                deregistered.as_mut().enable();
                if self.running() == 0 {
                    return;
                }
                deregistered.await;
            }
        })
        .await
        .is_ok()
    }

    /// Stop the execution running under `generation`.
    ///
    /// Reports whether there was one to stop. `false` is not an error: the
    /// execution may have finished microseconds earlier, and the caller answers
    /// from the ledger, which knows what the registry has already forgotten.
    pub fn cancel(&self, generation: &str) -> bool {
        let entry = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(generation)
            .map(|entry| entry.cancel.clone());
        match entry {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => false,
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
    )]
    pub fn attach_pty(
        &self,
        generation: &str,
        stream_id: String,
        session_target_id: String,
        registration_generation: u64,
        worker_incarnation: u64,
        mut writer: Box<dyn Write + Send>,
        master: Box<dyn MasterPty + Send>,
    ) -> Result<(), String> {
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if !running.contains_key(generation) {
            return Err("PTY execution is no longer registered".to_string());
        }
        let mut pty = self.pty.lock().unwrap_or_else(|e| e.into_inner());
        if pty.contains_key(generation) {
            return Err("PTY execution already has a live stream".to_string());
        }
        // Each PTY owns a single ordered writer thread so a blocked `write_all`
        // or `resize` never holds `self.pty` and cannot deadlock cancel/detach.
        let (io_tx, io_rx) = std::sync::mpsc::sync_channel::<PtyIoOp>(PTY_CONTROL_QUEUE_CAP);
        let io_cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&io_cancel);
        let thread_registry = self.clone();
        let thread_generation = generation.to_string();
        std::thread::Builder::new()
            .name("pty-writer".to_string())
            .spawn(move || {
                while let Ok(op) = io_rx.recv() {
                    if thread_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let result = match op {
                        PtyIoOp::Input(data) => writer
                            .write_all(&data)
                            .and_then(|_| writer.flush())
                            .map_err(|error| format!("PTY input write failed: {error}")),
                        PtyIoOp::Resize(size) => master
                            .resize(size)
                            .map_err(|error| format!("PTY resize failed: {error}")),
                    };
                    if let Err(message) = result {
                        if !thread_cancel.load(Ordering::Acquire) {
                            log::warn!("{message} generation={thread_generation}");
                            thread_registry
                                .stop_pty(&thread_generation, PtyCloseReason::InternalError);
                        }
                        break;
                    }
                }
            })
            .map_err(|error| format!("failed to spawn PTY writer thread: {error}"))?;
        pty.insert(
            generation.to_string(),
            PtyControl {
                stream_id,
                session_target_id,
                registration_generation,
                worker_incarnation,
                next_sequence: 0,
                input_frames: 0,
                input_bytes: 0,
                stop_reason: None,
                io_tx: Some(io_tx),
                io_cancel,
            },
        );
        Ok(())
    }

    /// Write one opaque frame. Sequence advances exactly once and any mismatch
    /// is terminal: callers cancel the whole execution rather than retry bytes.
    pub fn write_pty_input(&self, frame: PtyInputFrame) -> Result<(), PtyControlFailure> {
        frame.validate().map_err(|message| {
            PtyControlFailure::new(PtyCloseReason::SequenceViolation, message)
        })?;
        let mut pty = self.pty.lock().unwrap_or_else(|e| e.into_inner());
        let control = pty.get_mut(&frame.execution_generation).ok_or_else(|| {
            PtyControlFailure::new(PtyCloseReason::SessionStale, "PTY execution is not live")
        })?;
        validate_frame_binding(
            control,
            &frame.stream_id,
            &frame.session_target_id,
            frame.registration_generation,
            frame.worker_incarnation,
            frame.sequence,
        )?;
        control.next_sequence = control.next_sequence.checked_add(1).ok_or_else(|| {
            PtyControlFailure::new(
                PtyCloseReason::SequenceViolation,
                "PTY input sequence exhausted",
            )
        })?;
        let input_bytes = frame.data.len().min(u64::MAX as usize) as u64;
        let tx = control.io_tx.as_ref().ok_or_else(|| {
            PtyControlFailure::new(PtyCloseReason::SessionStale, "PTY writer is closed")
        })?;
        match tx.try_send(PtyIoOp::Input(frame.data)) {
            Ok(()) => {
                control.input_frames = control.input_frames.saturating_add(1);
                control.input_bytes = control.input_bytes.saturating_add(input_bytes);
                Ok(())
            }
            Err(std::sync::mpsc::TrySendError::Full(_)) => Err(PtyControlFailure::new(
                PtyCloseReason::SlowConsumer,
                "PTY input queue is full",
            )),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(PtyControlFailure::new(
                PtyCloseReason::SessionStale,
                "PTY writer disconnected",
            )),
        }
    }

    /// Drop the master-side writer and resize handle before waiting for the
    /// output reader to observe EOF. Returning only counters keeps opaque input
    /// bytes out of every completion/error path.
    pub fn detach_pty(&self, generation: &str) -> PtyInputStats {
        self.pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(generation)
            .map_or_else(PtyInputStats::default, |control| PtyInputStats {
                frames: control.input_frames,
                bytes: control.input_bytes,
            })
    }

    pub fn resize_pty(&self, frame: PtyResizeFrame) -> Result<(), PtyControlFailure> {
        frame.validate().map_err(|message| {
            PtyControlFailure::new(PtyCloseReason::SequenceViolation, message)
        })?;
        let mut pty = self.pty.lock().unwrap_or_else(|e| e.into_inner());
        let control = pty.get_mut(&frame.execution_generation).ok_or_else(|| {
            PtyControlFailure::new(PtyCloseReason::SessionStale, "PTY execution is not live")
        })?;
        validate_frame_binding(
            control,
            &frame.stream_id,
            &frame.session_target_id,
            frame.registration_generation,
            frame.worker_incarnation,
            frame.sequence,
        )?;
        control.next_sequence = control.next_sequence.checked_add(1).ok_or_else(|| {
            PtyControlFailure::new(
                PtyCloseReason::SequenceViolation,
                "PTY input sequence exhausted",
            )
        })?;
        let tx = control.io_tx.as_ref().ok_or_else(|| {
            PtyControlFailure::new(PtyCloseReason::SessionStale, "PTY writer is closed")
        })?;
        match tx.try_send(PtyIoOp::Resize(PtySize {
            rows: frame.rows,
            cols: frame.cols,
            pixel_width: 0,
            pixel_height: 0,
        })) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(_)) => Err(PtyControlFailure::new(
                PtyCloseReason::SlowConsumer,
                "PTY control queue is full",
            )),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(PtyControlFailure::new(
                PtyCloseReason::SessionStale,
                "PTY writer disconnected",
            )),
        }
    }

    /// Record the terminal reason before notifying the executor. The first
    /// reason wins, so a later generic disconnect cannot overwrite a precise
    /// sequence/session failure already observed by the ordered control lane.
    pub fn stop_pty(&self, generation: &str, reason: PtyCloseReason) -> bool {
        if let Some(control) = self
            .pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(generation)
        {
            control.stop_reason.get_or_insert(reason);
            control.io_cancel.store(true, Ordering::Release);
            control.io_tx.take();
        }
        self.cancel(generation)
    }

    /// Stop only when every volatile carrier fence still names this exact PTY.
    /// A stale teardown is intentionally a no-op even when its generation was
    /// accidentally reused by a later worker incarnation.
    pub fn stop_pty_bound(
        &self,
        generation: &str,
        stream_id: &str,
        session_target_id: &str,
        registration_generation: u64,
        worker_incarnation: u64,
        reason: PtyCloseReason,
    ) -> bool {
        let matches = {
            let mut pty = self.pty.lock().unwrap_or_else(|e| e.into_inner());
            let Some(control) = pty.get_mut(generation) else {
                return false;
            };
            if control.stream_id != stream_id
                || control.session_target_id != session_target_id
                || control.registration_generation != registration_generation
                || control.worker_incarnation != worker_incarnation
            {
                return false;
            }
            control.stop_reason.get_or_insert(reason);
            control.io_cancel.store(true, Ordering::Release);
            control.io_tx.take();
            true
        };
        matches && self.cancel(generation)
    }

    pub fn pty_stop_reason(&self, generation: &str) -> Option<PtyCloseReason> {
        self.pty
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(generation)
            .and_then(|control| control.stop_reason)
    }

    /// How many commands are running right now.
    pub fn running(&self) -> usize {
        self.running.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub(crate) fn interrupt_desktop(&self, fence: &DesktopFence) {
        let generations = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, entry)| {
                entry
                    .desktop
                    .as_ref()
                    .is_some_and(|binding| fence.revoked(binding))
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for generation in generations {
            self.stop_pty(&generation, PtyCloseReason::Cancelled);
        }
    }

    pub fn cancel_all(&self) -> u32 {
        let entries = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|entry| entry.cancel.clone())
            .collect::<Vec<_>>();
        for cancel in &entries {
            cancel.cancel();
        }
        entries.len().min(u32::MAX as usize) as u32
    }
}

fn validate_frame_binding(
    control: &PtyControl,
    stream_id: &str,
    session_target_id: &str,
    registration_generation: u64,
    worker_incarnation: u64,
    sequence: u64,
) -> Result<(), PtyControlFailure> {
    if control.stream_id != stream_id {
        return Err(PtyControlFailure::new(
            PtyCloseReason::SessionStale,
            "PTY stream binding is stale",
        ));
    }
    if control.session_target_id != session_target_id
        || control.registration_generation != registration_generation
        || control.worker_incarnation != worker_incarnation
    {
        return Err(PtyControlFailure::new(
            PtyCloseReason::SessionStale,
            "PTY session binding is stale",
        ));
    }
    if control.next_sequence != sequence {
        return Err(PtyControlFailure::new(
            PtyCloseReason::SequenceViolation,
            format!(
                "PTY input sequence violation: expected {}, received {}",
                control.next_sequence, sequence
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_execution_can_be_stopped_by_generation() {
        let registry = ExecRegistry::new();
        let (cancel, _guard) = registry.register("gen-1");
        let watcher = cancel.subscribe();
        assert!(!*watcher.borrow());

        assert!(registry.cancel("gen-1"));
        assert!(*watcher.borrow(), "the execution was not asked to stop");
    }

    /// A cancel naming an execution this worker is not running is answered "no",
    /// not an error — the caller falls back to the ledger, which remembers.
    #[test]
    fn cancelling_an_unknown_generation_reports_nothing_to_stop() {
        let registry = ExecRegistry::new();
        assert!(!registry.cancel("never-registered"));
    }

    /// Deregistration happens on drop, so no exit path can leave a finished
    /// execution registered and have a later cancel appear to succeed.
    #[test]
    fn an_execution_deregisters_itself_however_it_ends() {
        let registry = ExecRegistry::new();
        {
            let (_cancel, _guard) = registry.register("gen-1");
            assert_eq!(registry.running(), 1);
        }
        assert_eq!(registry.running(), 0);
        assert!(!registry.cancel("gen-1"));
    }

    /// One generation's cancel does not touch another's.
    #[test]
    fn desktop_interrupt_stops_a_command_without_stopping_another_connection_or_independent_task() {
        use desk_agent_protocol::desktop_assistance::InterruptDesktopActionsPayload;
        let registry = ExecRegistry::new();
        let binding = DesktopActionBinding {
            controller_connection_id: "ctrl".into(),
            connection_epoch: "e".into(),
            conversation_id: "chat".into(),
            mode_revision: 7,
            control_revision: 8,
        };
        let (a, _ga) = registry.register_desktop("a", Some(binding.clone()));
        let (b, _gb) = registry.register_desktop(
            "b",
            Some(DesktopActionBinding {
                controller_connection_id: "other".into(),
                ..binding.clone()
            }),
        );
        let (c, _gc) = registry.register("independent");
        let (d, _gd) = registry.register_desktop(
            "resumed",
            Some(DesktopActionBinding {
                control_revision: 9,
                ..binding.clone()
            }),
        );
        let mut fence = DesktopFence::default();
        fence.apply(&InterruptDesktopActionsPayload {
            scope_only: false,
            binding,
        });
        registry.interrupt_desktop(&fence);
        assert!(*a.subscribe().borrow());
        assert!(!*b.subscribe().borrow());
        assert!(!*c.subscribe().borrow());
        assert!(!*d.subscribe().borrow());
    }

    #[test]
    fn stopping_one_execution_leaves_the_others_running() {
        let registry = ExecRegistry::new();
        let (a, _ga) = registry.register("gen-a");
        let (b, _gb) = registry.register("gen-b");
        registry.cancel("gen-a");
        assert!(*a.subscribe().borrow());
        assert!(
            !*b.subscribe().borrow(),
            "an unrelated execution was stopped"
        );
    }

    /// Output is readable only while its execution is registered, and the
    /// read is capped at the protocol maximum, in whole lines.
    #[test]
    fn background_output_is_readable_while_registered() {
        let registry = ExecRegistry::new();
        let output = Arc::new(ExecOutputBuffer::new(Default::default()));
        output.push(
            crate::worker::exec_output::OutputStream::Stdout,
            "0123456789\n".repeat(4_000).as_bytes(),
        );
        {
            let (_cancel, _guard) = registry.register("gen-bg");
            registry.attach_output("gen-bg", output);
            let tail = registry.read_output("gen-bg", u32::MAX).expect("readable");
            // As many whole lines as fit in the protocol maximum.
            let max = desk_agent_protocol::exec_lifecycle::MAX_READ_OUTPUT_BYTES as usize;
            assert_eq!(tail.stdout, "0123456789\n".repeat(max / 11));
            assert_eq!(tail.stdout_total_bytes, 44_000);
            assert!(registry.read_output("gen-other", 10).is_none());
        }
        assert!(registry.read_output("gen-bg", 10).is_none());
    }

    /// Waiting for idle returns once the last execution deregisters, and
    /// dropping the stop guard asks every running execution to stop.
    #[tokio::test]
    async fn idle_is_observed_and_the_drop_guard_stops_everything() {
        let registry = ExecRegistry::new();
        let (cancel, guard) = registry.register("gen-a");
        let watcher = cancel.subscribe();
        assert!(
            !registry
                .wait_idle(std::time::Duration::from_millis(50))
                .await
        );
        drop(registry.stop_on_drop());
        assert!(
            *watcher.borrow(),
            "the drop guard did not stop the execution"
        );
        let waiter = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.wait_idle(std::time::Duration::from_secs(5)).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(guard);
        assert!(waiter.await.unwrap());
    }

    #[test]
    fn cancel_all_stops_every_running_execution() {
        let registry = ExecRegistry::new();
        let (first, _first_guard) = registry.register("gen-a");
        let (second, _second_guard) = registry.register("gen-b");

        assert_eq!(registry.cancel_all(), 2);
        assert!(*first.subscribe().borrow());
        assert!(*second.subscribe().borrow());
    }

    #[test]
    fn blocked_pty_writer_does_not_deadlock_stop_or_detach() {
        use std::sync::Barrier;

        struct BlockingWriter {
            entered: mpsc::SyncSender<()>,
            release: Arc<Barrier>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.entered.send(());
                self.release.wait();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct DummyMaster;
        impl MasterPty for DummyMaster {
            fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
                Ok(())
            }
            fn get_size(&self) -> anyhow::Result<PtySize> {
                Ok(PtySize::default())
            }
            fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
                Err(anyhow::anyhow!("unused"))
            }
            fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
                Err(anyhow::anyhow!("unused"))
            }
            fn tty_name(&self) -> Option<std::path::PathBuf> {
                None
            }
            #[cfg(unix)]
            fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
                None
            }
            #[cfg(unix)]
            fn process_group_leader(&self) -> Option<libc::pid_t> {
                None
            }
        }

        use std::sync::mpsc;
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let release = Arc::new(Barrier::new(2));
        let registry = ExecRegistry::new();
        let (cancel, _guard) = registry.register("gen-blocked");
        let watcher = cancel.subscribe();
        registry
            .attach_pty(
                "gen-blocked",
                "s1".into(),
                "t1".into(),
                1,
                1,
                Box::new(BlockingWriter {
                    entered: entered_tx,
                    release: Arc::clone(&release),
                }),
                Box::new(DummyMaster),
            )
            .unwrap();
        registry
            .write_pty_input(PtyInputFrame {
                stream_id: "s1".into(),
                execution_generation: "gen-blocked".into(),
                session_target_id: "t1".into(),
                registration_generation: 1,
                worker_incarnation: 1,
                sequence: 0,
                data: b"hi".to_vec(),
            })
            .unwrap();
        // Wait until the writer thread is actively blocked inside `write`.
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        // `stop_pty` and `detach_pty` must complete immediately without waiting for `release`.
        assert!(registry.stop_pty("gen-blocked", PtyCloseReason::Cancelled));
        assert!(*watcher.borrow());
        let stats = registry.detach_pty("gen-blocked");
        assert_eq!(stats.frames, 1);
        assert_eq!(stats.bytes, 2);
        release.wait();
    }
}
