//! Task-addressed execution state with independent late-result reconciliation.
use super::{ActionIdentity, ExecutionState};
use desk_agent_protocol::exec::ExecRunMode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownExecution {
    pub placeholder_message_id: String,
    pub since: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundExecution {
    pub action: ActionIdentity,
    pub unknown: Option<UnknownExecution>,
    /// The run mode of a running task; an unknown outcome is always awaited.
    #[serde(default, skip_serializing_if = "ExecRunMode::is_foreground")]
    pub run_mode: ExecRunMode,
}

impl BackgroundExecution {
    fn state(&self) -> ExecutionState {
        match &self.unknown {
            Some(unknown) => ExecutionState::OutcomeUnknown {
                action: self.action.clone(),
                placeholder_message_id: unknown.placeholder_message_id.clone(),
                since: unknown.since.clone(),
            },
            None => ExecutionState::Executing {
                action: self.action.clone(),
                run_mode: self.run_mode,
            },
        }
    }
}

impl ExecutionState {
    pub fn validate(&self) -> Result<(), String> {
        let tasks = self.tasks();
        for (index, action) in tasks.iter().enumerate() {
            if tasks[..index].iter().any(|other| {
                (other.kind == action.kind && other.work_id == action.work_id)
                    || other.execution_id == action.execution_id
                    || other.action_request_id == action.action_request_id
            }) {
                return Err("ambiguous background task identity".into());
            }
        }
        Ok(())
    }

    pub fn states(&self) -> Vec<Self> {
        match self {
            Self::None => vec![],
            Self::Concurrent {
                tasks,
                interrupted_since,
            } => {
                let mut result: Vec<_> = tasks.iter().map(BackgroundExecution::state).collect();
                if let Some(since) = interrupted_since {
                    result.push(Self::Interrupted {
                        since: since.clone(),
                    });
                }
                result
            }
            other => vec![other.clone()],
        }
    }

    pub fn tasks(&self) -> Vec<&ActionIdentity> {
        match self {
            Self::Executing { action, .. } | Self::OutcomeUnknown { action, .. } => vec![action],
            Self::Concurrent { tasks, .. } => tasks.iter().map(|task| &task.action).collect(),
            _ => vec![],
        }
    }

    pub fn task(&self, task_id: &str) -> Option<&ActionIdentity> {
        self.tasks()
            .into_iter()
            .find(|action| action.action_request_id == task_id)
    }

    /// The tasks whose result the conversation waits for: every task except a
    /// running background command, which is a resident service. Goal
    /// completion, `wait_for_task` and a goal's wait use this set; result
    /// delivery, recovery and settlement still cover every task.
    pub fn awaited_tasks(&self) -> Vec<&ActionIdentity> {
        let running_services = self.background_tasks();
        self.tasks()
            .into_iter()
            .filter(|action| !running_services.contains(action))
            .collect()
    }

    /// Whether any execution state other than a running background service
    /// remains: an awaited command, an unknown outcome or an interruption.
    pub fn awaits_work(&self) -> bool {
        self.states().iter().any(
            |state| !matches!(state, Self::Executing { run_mode, .. } if run_mode.is_background()),
        )
    }

    /// The running background commands of this conversation.
    pub fn background_tasks(&self) -> Vec<&ActionIdentity> {
        match self {
            Self::Executing { action, run_mode } if run_mode.is_background() => vec![action],
            Self::Concurrent { tasks, .. } => tasks
                .iter()
                .filter(|task| task.unknown.is_none() && task.run_mode.is_background())
                .map(|task| &task.action)
                .collect(),
            _ => vec![],
        }
    }

    /// Whether `task_id` names a running background command.
    pub fn is_background_task(&self, task_id: &str) -> bool {
        self.background_tasks()
            .iter()
            .any(|action| action.action_request_id == task_id)
    }

    pub fn execution(&self, execution_id: &str) -> Option<Self> {
        self.states().into_iter().find(|state| {
            state
                .waitable_task()
                .is_some_and(|a| a.execution_id == execution_id)
        })
    }

    pub fn contains(&self, action: &ActionIdentity) -> bool {
        self.task(&action.action_request_id) == Some(action)
    }

    pub fn has_unresolved_outcome(&self) -> bool {
        self.states().iter().any(|state| {
            matches!(
                state,
                Self::OutcomeUnknown { .. } | Self::Interrupted { .. }
            )
        })
    }

    pub fn is_running(&self) -> bool {
        self.states()
            .iter()
            .any(|state| matches!(state, Self::Executing { .. }))
    }

    /// Whether a foreground command is still running; a running background
    /// service is not awaited.
    pub fn running_awaited(&self) -> bool {
        self.states().iter().any(
            |state| matches!(state, Self::Executing { run_mode, .. } if !run_mode.is_background()),
        )
    }

    pub fn interrupted(&self) -> bool {
        self.states()
            .iter()
            .any(|state| matches!(state, Self::Interrupted { .. }))
    }

    pub fn unknown(&self) -> Option<Self> {
        self.states()
            .into_iter()
            .find(|state| matches!(state, Self::OutcomeUnknown { .. }))
    }

    pub fn remove(&mut self, action: &ActionIdentity) {
        let states = self
            .states()
            .into_iter()
            .filter(|state| state.waitable_task() != Some(action))
            .collect();
        *self = Self::from_states(states);
    }

    /// Replace only the exact task; never clear siblings on a terminal receipt.
    pub fn insert(&mut self, state: Self) {
        let mut states = self.states();
        for next in state.states() {
            if let Some(action) = next.waitable_task() {
                states.retain(|old| old.waitable_task() != Some(action));
            }
            states.push(next);
        }
        *self = Self::from_states(states);
    }

    pub fn from_states(states: Vec<Self>) -> Self {
        let mut tasks = Vec::new();
        let mut interrupted_since = None;
        for state in states.into_iter().flat_map(|state| state.states()) {
            match state {
                Self::Executing { action, run_mode } => tasks.push(BackgroundExecution {
                    action,
                    unknown: None,
                    run_mode,
                }),
                Self::OutcomeUnknown {
                    action,
                    placeholder_message_id,
                    since,
                } => tasks.push(BackgroundExecution {
                    action,
                    unknown: Some(UnknownExecution {
                        placeholder_message_id,
                        since,
                    }),
                    run_mode: ExecRunMode::Foreground,
                }),
                Self::Interrupted { since } => interrupted_since = Some(since),
                Self::None | Self::Concurrent { .. } => unreachable!("flattened execution state"),
            }
        }
        if tasks.is_empty() {
            return interrupted_since.map_or(Self::None, |since| Self::Interrupted { since });
        }
        if tasks.len() == 1 && interrupted_since.is_none() {
            return tasks.remove(0).state();
        }
        Self::Concurrent {
            tasks,
            interrupted_since,
        }
    }
}
