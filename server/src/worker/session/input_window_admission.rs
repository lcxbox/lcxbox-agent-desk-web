//! Admission of Computer Use actions around the on-demand input monitor.
//!
//! The worker loop also carries remote keyboard and mouse input, so an action
//! whose monitor is not running yet does not wait there: it is parked here, a
//! task waits for the monitor start, and the same plan is queued again on the
//! loop. A cancel for a parked action is answered here, and every action is
//! checked against its own expiry before any preflight touches a file.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use desk_agent_protocol::computer_use::{ComputerActionCancel, SealedComputerActionPlan};
use tokio::time::Instant;

use crate::worker::agent::computer_use_writer::InputMonitorNeed;
use crate::worker::agent::input_monitor_control::{InputWindow, deadline_from_expiry};

type Outcome = Arc<Mutex<Option<Result<(), String>>>>;

struct Wait {
    work_id: String,
    action_request_id: String,
    approved_actor_id: String,
    cancelled: bool,
    outcome: Outcome,
}

/// Actions parked until their input monitor start finishes, keyed by
/// execution generation.
#[derive(Default)]
pub(super) struct ColdStartWaits {
    waits: HashMap<String, Wait>,
}

impl ColdStartWaits {
    /// Park `plan`, wait for the monitor in a task, then call `requeue` so the
    /// plan re-enters the loop and [`Self::finish`] decides its admission.
    pub(super) fn begin(
        &mut self,
        plan: &SealedComputerActionPlan,
        need: InputMonitorNeed,
        window: InputWindow,
        requeue: impl FnOnce() + Send + 'static,
    ) {
        let outcome = Outcome::default();
        self.waits.insert(
            plan.execution_generation.clone(),
            Wait {
                work_id: plan.work_id.clone(),
                action_request_id: plan.action_request_id.clone(),
                approved_actor_id: plan.approved_actor_id.clone(),
                cancelled: false,
                outcome: Arc::clone(&outcome),
            },
        );
        let deadline = plan_deadline(plan);
        tokio::spawn(async move {
            let result = await_input_window_for_plan(&window, deadline, need).await;
            *outcome
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
            requeue();
        });
    }

    pub(super) fn discard(&mut self, generation: &str) {
        self.waits.remove(generation);
    }

    /// Match a cancel with the same key a writer lease uses. A parked action
    /// that is cancelled never starts.
    pub(super) fn cancel(
        &mut self,
        cancel: &ComputerActionCancel,
        approved_actor_id: &str,
    ) -> bool {
        let Some(wait) = self.waits.get_mut(&cancel.execution_generation) else {
            return false;
        };
        if wait.work_id != cancel.work_id
            || wait.action_request_id != cancel.action_request_id
            || wait.approved_actor_id != approved_actor_id
        {
            return false;
        }
        wait.cancelled = true;
        true
    }

    /// `None` when `plan` was not parked. Otherwise whether it may go on to
    /// its preflight, or why it did not start.
    pub(super) fn finish(&mut self, plan: &SealedComputerActionPlan) -> Option<Result<(), String>> {
        let wait = self.waits.get(&plan.execution_generation)?;
        let outcome = wait
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(outcome) = outcome else {
            return Some(Err(
                "this action is already waiting for the local input monitor".into(),
            ));
        };
        let wait = self.waits.remove(&plan.execution_generation)?;
        Some(if wait.cancelled {
            Err("the action was cancelled before it started".into())
        } else {
            outcome
        })
    }
}

/// The monotonic deadline of a plan's own expiry. A malformed expiry is
/// already due.
pub(super) fn plan_deadline(plan: &SealedComputerActionPlan) -> Instant {
    let now = jiff::Timestamp::now();
    deadline_from_expiry(
        desk_utils::datetime::parse_rfc3339(&plan.expires_at).unwrap_or(now),
        now,
        Instant::now(),
    )
}

/// Wait until the monitor runs. Only an action that requires it fails when it
/// cannot start; the others continue as they would without a monitor.
pub(super) async fn await_input_window_for_plan(
    window: &InputWindow,
    deadline: Instant,
    need: InputMonitorNeed,
) -> Result<(), String> {
    match window.open_until(deadline).await {
        Ok(()) => Ok(()),
        Err(error) if need == InputMonitorNeed::Required => {
            Err(format!("the local input monitor could not start: {error}"))
        }
        Err(error) => {
            log::debug!("Computer Use action continues without the input monitor: {error}");
            Ok(())
        }
    }
}

/// Every action is checked against its expiry before its preflight, which may
/// open and hash a source file.
pub(super) fn admit_unexpired(
    plan: &SealedComputerActionPlan,
    now: jiff::Timestamp,
) -> Result<(), String> {
    match desk_utils::datetime::parse_rfc3339(&plan.expires_at) {
        Ok(expires_at) if expires_at > now => Ok(()),
        _ => Err("the Computer Use authorization expired before the action started".into()),
    }
}

#[cfg(test)]
pub(super) mod tests;
