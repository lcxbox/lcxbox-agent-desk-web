//! The host's own ceiling on how many commands may run at once.
//!
//! The manager schedules executions across many hosts and can cap them centrally,
//! but that cap only binds work the manager dispatched. A control end talking to
//! an open-source signal server reaches this host directly, and a host that
//! trusted the central cap alone would accept as many concurrent commands as it
//! was sent. The limit therefore lives here too, applied to every path.
//!
//! # Why this is not the ledger
//!
//! The ledger answers "did this dispatch already happen", and its answers are
//! permanent so a redelivery can never run twice. Capacity asks "how many are
//! running *now*", and stale answers are actively harmful: an execution the host
//! lost track of would occupy a slot for ever and the host would slowly refuse
//! all work. The two want opposite lifetimes, so they are kept apart.
//!
//! # Self-healing
//!
//! A foreground slot is held under a deadline derived from the command's own
//! timeout rather than released only on completion. If a worker dies without
//! reporting, its slots free themselves once the commands could no longer
//! legitimately still be running — no crash-recovery plumbing required, and no
//! path by which a lost execution permanently shrinks the host's capacity.
//!
//! # Background slots
//!
//! A background execution has no timeout, so its slot has no deadline and is
//! counted against its own ceiling. It is released by the execution's terminal
//! result (which a stop also produces), by the retirement of the worker running
//! it, or — before it reached the worker — by the command switch or the AI
//! switch turning off. Expiring it instead would first lose the worker binding
//! that stopping the process needs.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use desk_agent_protocol::exec::ExecRunMode;
use desk_ipc_protocol::message::WorkerKey;

use super::worker_manager::{ExecWorkerTarget, WorkerIncarnation};

/// Frozen dispatch destination and controlling channel. A central cancellation
/// has no browser channel; it must still target the originally admitted worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecBinding {
    pub target: ExecWorkerTarget,
    pub owner_connection_id: Option<String>,
    pub daemon_pty: bool,
}

struct Slot {
    run_mode: ExecRunMode,
    /// When a foreground slot may be reclaimed without a report. A background
    /// slot has none.
    deadline: Option<Instant>,
    binding: Option<ExecBinding>,
    /// The plan has been handed to the worker's queue.
    enqueued: bool,
}

impl Slot {
    fn live(&self, now: Instant) -> bool {
        self.deadline.is_none_or(|deadline| deadline > now)
    }
}

/// Grace added to a command's own timeout before its slot is reclaimed, covering
/// the spawn, the snapshot scans around a mutating AI command (which do not
/// count against its timeout), the result's trip back, and clock jitter.
/// Generous on purpose: reclaiming a slot early would let one more command run
/// than the ceiling allows, which is the failure this exists to prevent.
const SLOT_GRACE: Duration =
    Duration::from_millis(30_000 + desk_agent_protocol::exec::EXEC_SNAPSHOT_TIME_BUDGET_MS as u64);

/// Refusal returned when the host is already at its ceiling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityFull {
    pub running: usize,
    pub limit: usize,
    pub run_mode: ExecRunMode,
}

impl std::fmt::Display for CapacityFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.run_mode {
            ExecRunMode::Foreground => write!(
                f,
                "this device is already running {} of {} permitted commands",
                self.running, self.limit
            ),
            ExecRunMode::Background => write!(
                f,
                "this device is already running {} background tasks (limit {}); stop tasks \
                 this conversation no longer needs with command_stop, or ask the device owner \
                 to raise the limit",
                self.running, self.limit
            ),
        }
    }
}

/// Why a plan was not handed to its worker.
pub const RESERVATION_GONE: &str = "execution capacity reservation is no longer current";

/// Live count of executions this host has accepted and not yet accounted for.
#[derive(Default)]
pub struct ExecCapacity {
    /// Generation → the moment its slot may be reclaimed even without a report.
    slots: Mutex<HashMap<String, Slot>>,
}

impl ExecCapacity {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a slot for `generation`, or refuse if the host already runs
    /// `limit` executions of the same run mode.
    ///
    /// Re-admitting a generation that already holds a slot is not an error and
    /// does not consume a second one: the ledger has already decided whether that
    /// dispatch may proceed, and capacity must not double-count one execution.
    /// Returns whether this call created a slot, so a duplicate ledger lookup
    /// cannot release the original execution's destination or capacity.
    /// `timeout` bounds a foreground slot only.
    pub fn try_admit(
        &self,
        generation: &str,
        run_mode: ExecRunMode,
        limit: usize,
        timeout: Duration,
    ) -> Result<bool, CapacityFull> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        slots.retain(|_, slot| slot.live(now));

        if slots.contains_key(generation) {
            return Ok(false);
        }
        let running = slots
            .values()
            .filter(|slot| slot.run_mode == run_mode)
            .count();
        if running >= limit {
            return Err(CapacityFull {
                running,
                limit,
                run_mode,
            });
        }
        slots.insert(
            generation.to_string(),
            Slot {
                run_mode,
                deadline: run_mode.is_foreground().then(|| now + timeout + SLOT_GRACE),
                binding: None,
                enqueued: false,
            },
        );
        Ok(true)
    }

    /// Bind before native dispatch. A lost or rebound slot cannot dispatch to a
    /// replacement worker, even if the selected desktop has the same name.
    pub fn bind(&self, generation: &str, binding: ExecBinding) -> Result<(), String> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots
            .get_mut(generation)
            .filter(|slot| slot.live(Instant::now()))
            .ok_or_else(|| RESERVATION_GONE.to_string())?;
        match slot.binding.as_ref() {
            Some(current) if current != &binding => {
                Err("execution destination cannot be rebound".into())
            }
            Some(_) => Ok(()),
            None => {
                slot.binding = Some(binding);
                Ok(())
            }
        }
    }

    pub fn binding_for_owner(
        &self,
        generation: &str,
        owner_connection_id: Option<&str>,
    ) -> Option<ExecBinding> {
        let slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots
            .get(generation)
            .filter(|slot| slot.live(Instant::now()))
            .and_then(|slot| slot.binding.as_ref())
            .filter(|binding| binding.owner_connection_id.as_deref() == owner_connection_id)
            .cloned()
    }

    /// Hand a bound plan to its worker: `send` runs inside the slot's critical
    /// section, so it happens only while the slot is still current and still
    /// bound, and a concurrent switch-off either sees it queued or finds it
    /// gone. The caller obtained the worker's sender beforehand.
    pub fn enqueue(
        &self,
        generation: &str,
        send: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = slots
            .get_mut(generation)
            .filter(|slot| slot.live(Instant::now()) && slot.binding.is_some())
            .ok_or_else(|| RESERVATION_GONE.to_string())?;
        send()?;
        slot.enqueued = true;
        Ok(())
    }

    /// The command switch or the AI switch turned off. Called while the
    /// settings write lock is held (lock order: settings, then slots), so no
    /// background admission can interleave. Background slots whose plan has
    /// not reached the worker are released, which makes their dispatch give
    /// up; the queued ones are returned with their bindings for the caller to
    /// cancel, and keep counting until their terminal result.
    pub fn stop_background(&self) -> Vec<(String, ExecBinding)> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|_, slot| !slot.run_mode.is_background() || slot.enqueued);
        slots
            .iter()
            .filter(|(_, slot)| slot.run_mode.is_background())
            .filter_map(|(generation, slot)| Some((generation.clone(), slot.binding.clone()?)))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn expire_foreground_for_test(&self, generation: &str) {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots.get_mut(generation).unwrap();
        assert!(slot.run_mode.is_foreground());
        slot.deadline = Some(Instant::now());
    }

    /// The frozen destination of an execution, whether or not its slot has
    /// passed its deadline. Output reads use this binding while the slot exists.
    pub fn binding(&self, generation: &str) -> Option<ExecBinding> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(generation)
            .and_then(|slot| slot.binding.clone())
    }

    /// Detach the central executions a worker instance was running, now that
    /// the instance is gone, and return their generations.
    ///
    /// For a foreground execution only the binding goes: its slot stays until
    /// its original deadline, because the command may outlive the worker that
    /// started it and freeing the slot early would let one more command run
    /// than the ceiling allows. A background slot has no deadline and is
    /// released here; a worker that exits normally has stopped its commands
    /// first. Expired slots are included, matching [`Self::binding`]. A
    /// daemon-run root PTY and a browser-owned execution do not depend on the
    /// worker for their result, so neither is touched.
    pub fn take_bound_to(
        &self,
        worker_key: Option<&WorkerKey>,
        incarnation: WorkerIncarnation,
    ) -> Vec<String> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let taken: Vec<String> = slots
            .iter_mut()
            .filter(|(_, slot)| {
                slot.binding.as_ref().is_some_and(|binding| {
                    !binding.daemon_pty
                        && binding.owner_connection_id.is_none()
                        && binding.target.worker_key.as_ref() == worker_key
                        && binding.target.source_incarnation == incarnation
                })
            })
            .map(|(generation, slot)| {
                slot.binding = None;
                generation.clone()
            })
            .collect();
        slots.retain(|generation, slot| {
            !slot.run_mode.is_background() || !taken.contains(generation)
        });
        taken
    }

    /// Give back a slot once the execution is accounted for — it finished, or it
    /// never started.
    pub fn release(&self, generation: &str) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(generation);
    }

    /// How many slots of `run_mode` are held right now, ignoring any whose
    /// deadline has passed.
    pub fn in_flight(&self, run_mode: ExecRunMode) -> usize {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        slots.retain(|_, slot| slot.live(now));
        slots
            .values()
            .filter(|slot| slot.run_mode == run_mode)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FG: ExecRunMode = ExecRunMode::Foreground;
    const BG: ExecRunMode = ExecRunMode::Background;

    const T: Duration = Duration::from_secs(10);

    /// A slot outlives the command's own timeout by the snapshot scans around
    /// a mutating AI command plus the spawn and result margin.
    #[test]
    fn the_slot_grace_covers_the_snapshot_budget() {
        assert_eq!(
            SLOT_GRACE,
            Duration::from_secs(30)
                + Duration::from_millis(u64::from(
                    desk_agent_protocol::exec::EXEC_SNAPSHOT_TIME_BUDGET_MS
                ))
        );
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("a", FG, 1, Duration::ZERO).is_ok());
        assert_eq!(
            cap.in_flight(FG),
            1,
            "a zero-timeout slot is held for the grace"
        );
    }

    /// The ceiling is enforced, and a released slot is immediately reusable.
    #[test]
    fn the_ceiling_bounds_concurrent_commands() {
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("a", FG, 2, T).is_ok());
        assert!(cap.try_admit("b", FG, 2, T).is_ok());
        assert_eq!(
            cap.try_admit("c", FG, 2, T),
            Err(CapacityFull {
                running: 2,
                limit: 2,
                run_mode: FG,
            })
        );

        cap.release("a");
        assert!(cap.try_admit("c", FG, 2, T).is_ok());
        assert_eq!(cap.in_flight(FG), 2);
    }

    /// Re-admitting the same dispatch does not consume a second slot; whether a
    /// redelivery may proceed at all is the ledger's decision, not capacity's.
    #[test]
    fn one_dispatch_never_holds_two_slots() {
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("a", FG, 1, T).is_ok());
        assert!(cap.try_admit("a", FG, 1, T).is_ok());
        assert_eq!(cap.in_flight(FG), 1);
    }

    /// A slot whose command could no longer be running is reclaimed without any
    /// report, so a worker that died without answering cannot permanently shrink
    /// the host's capacity.
    #[test]
    fn a_lost_execution_does_not_hold_its_slot_for_ever() {
        let cap = ExecCapacity::new();
        // A command whose deadline is already in the past: the worker vanished.
        cap.slots.lock().unwrap().insert(
            "lost".to_string(),
            Slot {
                run_mode: FG,
                deadline: Some(Instant::now() - Duration::from_secs(1)),
                binding: None,
                enqueued: false,
            },
        );

        assert_eq!(cap.in_flight(FG), 0, "the stale slot was not reclaimed");
        assert!(cap.try_admit("fresh", FG, 1, T).is_ok());
    }

    fn central_binding(worker: Option<&str>, incarnation: u64) -> ExecBinding {
        ExecBinding {
            target: ExecWorkerTarget {
                worker_key: worker.map(|session| WorkerKey {
                    session: desk_ipc_protocol::message::SessionKey {
                        platform_session_id: session.into(),
                        session_generation: 1,
                    },
                    desktop: desk_ipc_protocol::message::DesktopTarget::LinuxSession,
                }),
                source_incarnation: WorkerIncarnation::for_test(incarnation),
                session_target_id: worker.unwrap_or("legacy").into(),
                registration_generation: 1,
                wire_worker_incarnation: incarnation,
            },
            owner_connection_id: None,
            daemon_pty: false,
        }
    }

    /// Only the central executions of the departed worker instance are
    /// detached; their slots keep counting against the ceiling until their own
    /// deadlines, including a slot already past its deadline.
    #[test]
    fn a_departed_worker_releases_its_bindings_but_not_its_slots() {
        let cap = ExecCapacity::new();
        let lost = central_binding(Some("s1"), 7);
        let mut root_pty = lost.clone();
        root_pty.daemon_pty = true;
        let mut browser = lost.clone();
        browser.owner_connection_id = Some("browser".into());
        let mut replacement = lost.clone();
        replacement.target.source_incarnation = WorkerIncarnation::for_test(8);
        let other_session = central_binding(Some("s2"), 7);
        let legacy = central_binding(None, 7);
        for (generation, binding) in [
            ("lost", &lost),
            ("expired", &lost),
            ("root-pty", &root_pty),
            ("browser", &browser),
            ("replacement", &replacement),
            ("other-session", &other_session),
            ("legacy", &legacy),
        ] {
            assert!(cap.try_admit(generation, FG, 8, T).unwrap());
            cap.bind(generation, binding.clone()).unwrap();
        }
        cap.slots
            .lock()
            .unwrap()
            .get_mut("expired")
            .unwrap()
            .deadline = Some(Instant::now() - Duration::from_secs(1));

        let mut taken = cap.take_bound_to(
            lost.target.worker_key.as_ref(),
            WorkerIncarnation::for_test(7),
        );
        taken.sort();
        assert_eq!(taken, ["expired", "lost"]);
        assert_eq!(cap.binding("lost"), None);
        assert_eq!(cap.binding("expired"), None);
        for (generation, binding) in [
            ("root-pty", &root_pty),
            ("browser", &browser),
            ("replacement", &replacement),
            ("other-session", &other_session),
            ("legacy", &legacy),
        ] {
            assert_eq!(
                cap.binding(generation).as_ref(),
                Some(binding),
                "{generation}"
            );
        }
        assert_eq!(cap.in_flight(FG), 6, "the live detached slot still counts");
        assert_eq!(
            cap.try_admit("next", FG, 6, T),
            Err(CapacityFull {
                running: 6,
                limit: 6,
                run_mode: FG,
            })
        );
        assert!(
            cap.take_bound_to(
                lost.target.worker_key.as_ref(),
                WorkerIncarnation::for_test(7)
            )
            .is_empty(),
            "a generation is detached only once"
        );
        assert_eq!(
            cap.take_bound_to(None, WorkerIncarnation::for_test(7)),
            ["legacy"]
        );
    }

    /// Background and foreground slots are counted against their own limits:
    /// either kind at its ceiling leaves the other one admissible.
    #[test]
    fn background_and_foreground_are_counted_apart() {
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("bg-1", BG, 2, T).unwrap());
        assert!(cap.try_admit("bg-2", BG, 2, T).unwrap());
        let full = cap.try_admit("bg-3", BG, 2, T).unwrap_err();
        assert_eq!(
            full,
            CapacityFull {
                running: 2,
                limit: 2,
                run_mode: BG,
            }
        );
        assert!(full.to_string().contains("command_stop"), "{full}");
        assert!(cap.try_admit("fg-1", FG, 1, T).unwrap());
        assert!(cap.try_admit("fg-2", FG, 1, T).is_err());
        cap.release("bg-1");
        assert!(cap.try_admit("bg-3", BG, 2, T).unwrap());
        assert_eq!((cap.in_flight(FG), cap.in_flight(BG)), (1, 2));
    }

    /// A background slot has no deadline: with no report it stays, whatever
    /// the plan's timeout said.
    #[test]
    fn a_background_slot_never_expires_on_its_own() {
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("bg", BG, 4, Duration::ZERO).unwrap());
        assert_eq!(cap.slots.lock().unwrap()["bg"].deadline, None);
        cap.slots.lock().unwrap().insert(
            "old-fg".to_string(),
            Slot {
                run_mode: FG,
                deadline: Some(Instant::now() - Duration::from_secs(1)),
                binding: None,
                enqueued: false,
            },
        );
        assert_eq!(cap.in_flight(BG), 1);
        assert_eq!(cap.in_flight(FG), 0);
        cap.bind("bg", central_binding(Some("s1"), 1)).unwrap();
        assert!(cap.binding_for_owner("bg", None).is_some());
    }

    /// A plan reaches the worker only while its slot is current and bound.
    #[test]
    fn enqueue_requires_a_current_bound_slot() {
        let cap = ExecCapacity::new();
        let sent = std::cell::Cell::new(0);
        let send = || {
            sent.set(sent.get() + 1);
            Ok(())
        };
        assert_eq!(cap.enqueue("missing", send), Err(RESERVATION_GONE.into()));
        assert!(cap.try_admit("bg", BG, 4, T).unwrap());
        assert_eq!(cap.enqueue("bg", send), Err(RESERVATION_GONE.into()));
        cap.bind("bg", central_binding(Some("s1"), 1)).unwrap();
        assert_eq!(cap.enqueue("bg", send), Ok(()));
        assert_eq!(sent.get(), 1);
        assert_eq!(
            cap.enqueue("bg", || Err("closed".into())),
            Err("closed".into())
        );
    }

    /// Turning commands off releases the background slots whose plan has not
    /// reached the worker (their dispatch then gives up) and returns the
    /// queued ones for cancelling, which keep counting until their result.
    #[test]
    fn a_switch_off_releases_unqueued_and_returns_queued_background_slots() {
        let cap = ExecCapacity::new();
        let binding = central_binding(Some("s1"), 1);
        assert!(cap.try_admit("queued", BG, 4, T).unwrap());
        cap.bind("queued", binding.clone()).unwrap();
        cap.enqueue("queued", || Ok(())).unwrap();
        assert!(cap.try_admit("bound", BG, 4, T).unwrap());
        cap.bind("bound", binding.clone()).unwrap();
        assert!(cap.try_admit("admitted", BG, 4, T).unwrap());
        assert!(cap.try_admit("fg", FG, 4, T).unwrap());
        cap.bind("fg", binding.clone()).unwrap();
        cap.enqueue("fg", || Ok(())).unwrap();

        assert_eq!(
            cap.stop_background(),
            vec![("queued".to_string(), binding.clone())]
        );
        let sent = std::cell::Cell::new(false);
        for generation in ["bound", "admitted"] {
            assert_eq!(
                cap.enqueue(generation, || {
                    sent.set(true);
                    Ok(())
                }),
                Err(RESERVATION_GONE.into())
            );
            assert!(cap.bind(generation, binding.clone()).is_err());
        }
        assert!(!sent.get(), "a stopped dispatch reached the worker");
        // Reopened at once: the queued command still counts until it ends.
        assert!(cap.try_admit("next", BG, 1, T).is_err());
        assert_eq!(cap.in_flight(FG), 1);
        cap.release("queued");
        assert!(cap.try_admit("next", BG, 1, T).unwrap());
    }

    /// A departed worker's background slots are released with their
    /// bindings; another dispatch's unbound background slot is not.
    #[test]
    fn a_departed_worker_releases_its_background_slots() {
        let cap = ExecCapacity::new();
        let lost = central_binding(Some("s1"), 7);
        assert!(cap.try_admit("bg-lost", BG, 2, T).unwrap());
        cap.bind("bg-lost", lost.clone()).unwrap();
        assert!(cap.try_admit("bg-starting", BG, 2, T).unwrap());
        assert!(cap.try_admit("fg-lost", FG, 2, T).unwrap());
        cap.bind("fg-lost", lost.clone()).unwrap();

        let mut taken = cap.take_bound_to(
            lost.target.worker_key.as_ref(),
            WorkerIncarnation::for_test(7),
        );
        taken.sort();
        assert_eq!(taken, ["bg-lost", "fg-lost"]);
        assert_eq!(cap.in_flight(BG), 1, "only the starting slot remains");
        assert_eq!(
            cap.in_flight(FG),
            1,
            "a foreground slot waits for its deadline"
        );
        assert!(cap.try_admit("bg-next", BG, 2, T).unwrap());
    }

    /// A limit of zero refuses everything rather than admitting one.
    #[test]
    fn a_zero_limit_admits_nothing() {
        let cap = ExecCapacity::new();
        assert!(cap.try_admit("a", FG, 0, T).is_err());
    }

    #[test]
    fn deserialized_policy_clamps_capacity_limits() {
        use crate::model::settings::AiExecutionPolicy;
        for (raw_fg, expected_fg, raw_bg, expected_bg) in [
            (0_u32, 1_usize, 0_u32, 1_usize),
            (128, 128, 64, 64),
            (129, 128, 65, 64),
        ] {
            let policy: AiExecutionPolicy = toml::from_str(&format!(
                "max_concurrent_executions = {raw_fg}\nmax_background_executions = {raw_bg}\n"
            ))
            .unwrap();
            assert_eq!(policy.max_concurrent_executions() as usize, expected_fg);
            assert_eq!(policy.max_background_executions() as usize, expected_bg);

            let fg_cap = ExecCapacity::new();
            let fg_limit = policy.max_concurrent_executions() as usize;
            for i in 0..expected_fg {
                assert!(
                    fg_cap
                        .try_admit(&format!("fg-{i}"), FG, fg_limit, T)
                        .unwrap()
                );
            }
            assert!(fg_cap.try_admit("fg-overflow", FG, fg_limit, T).is_err());

            let bg_cap = ExecCapacity::new();
            let bg_limit = policy.max_background_executions() as usize;
            for i in 0..expected_bg {
                assert!(
                    bg_cap
                        .try_admit(&format!("bg-{i}"), BG, bg_limit, T)
                        .unwrap()
                );
            }
            assert!(bg_cap.try_admit("bg-overflow", BG, bg_limit, T).is_err());
        }
    }
    #[test]
    fn execution_destination_and_owner_are_immutable_and_expire_with_slot() {
        let cap = ExecCapacity::new();
        let binding = ExecBinding {
            target: ExecWorkerTarget {
                worker_key: None,
                source_incarnation: super::super::worker_manager::WorkerIncarnation::for_test(1),
                session_target_id: "session".into(),
                registration_generation: 0,
                wire_worker_incarnation: 0,
            },
            owner_connection_id: Some("browser".into()),
            daemon_pty: false,
        };
        assert!(cap.bind("generation", binding.clone()).is_err());
        assert!(cap.try_admit("generation", FG, 1, T).unwrap());
        cap.bind("generation", binding.clone()).unwrap();
        assert!(!cap.try_admit("generation", FG, 1, T).unwrap());
        assert_eq!(
            cap.binding_for_owner("generation", Some("browser")),
            Some(binding.clone())
        );
        assert!(cap.binding_for_owner("generation", None).is_none());
        let mut changed = binding.clone();
        changed.target.source_incarnation =
            super::super::worker_manager::WorkerIncarnation::for_test(2);
        assert!(cap.bind("generation", changed).is_err());
        cap.slots
            .lock()
            .unwrap()
            .get_mut("generation")
            .unwrap()
            .deadline = Some(Instant::now() - T);
        assert!(
            cap.binding_for_owner("generation", Some("browser"))
                .is_none()
        );
        assert!(cap.bind("generation", binding).is_err());
    }
}
