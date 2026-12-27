//! Tool registry and the server-authoritative exposure matrix.
//!
//! A [`RegisteredTool`] binds a model-facing [`ToolSpec`] to its optional device
//! [`Capability`] and its [`ToolEffect`]. Internal tools carry no device capability.
//! [`exposed_tools`] is the first line
//! of prompt-injection defence (§D8): the model is only ever shown the tools that
//! the current scope grants and the current mode permits — and a mutating tool is
//! independent of prior action failures.
//!
//! Read tools are exposed in every mode (reads are not "execution"); a mutating
//! tool is exposed only at `ConfirmEachAction` or higher. The same matrix is used
//! both to advertise tools to the model and to validate a tool call the model
//! returns, so the two can never disagree. External issue publication uses
//! separate host authority; device command switches do not grant that authority.

use desk_agent_protocol::{AgentScope, Capability};
use serde::{Deserialize, Serialize};

use crate::chat::ToolSpec;
use crate::session::{ExecutionState, TriggerOrigin};

/// Whether a tool reads state or changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    /// Reads device state; runs immediately, no approval.
    ReadOnly,
    /// Produces a typed proposal locally without performing device or external I/O.
    ActionPreview,
    /// Reads only the external issue targets selected in the accepted input.
    ExternalRead,
    /// Registers delivery to an original external issue under host publication authority.
    ExternalWrite,
    /// Changes device state; requires user approval before running.
    Mutating,
    /// Waits on the session's own in-flight background task; changes no device
    /// state and needs no capability grant. Exposed only while a task is running (or
    /// its outcome is still recoverable), so the model can actively await a result
    /// instead of ending the turn and being notified passively.
    WaitTask,
    /// Reads the output of, or stops, one of the session's own command tasks;
    /// changes no device state beyond taking back an already authorized
    /// command and needs no capability grant. Exposed while the session has a
    /// task, whatever the turn's mutation authority.
    TaskControl,
    /// Updates only the model-maintained, user-visible task projection stored in
    /// the current run. It grants no device authority and dispatches no work.
    RunProjection,
    /// Updates the bounded capability working set for the current input
    /// revision. It performs no Provider call and grants no authority.
    CapabilityDiscovery,
    /// Loads a bounded, re-authorized page of older user-visible messages from
    /// this same conversation. It grants no device or execution authority.
    ConversationHistory,
    /// Searches or reads other personal conversations under a frozen owner scope.
    AgentHistory,
    /// Reads current owner facts without any device capability or execution authority.
    MemoryQuery,
    /// Maintains stable owner facts; data controls require their own exact batch.
    MemoryWrite,
    /// Resolves one candidate directory and stores pending owner consent only.
    DirectoryPlanning,
    /// Ask the owner to clarify the original work.
    OwnerQuestion,
    /// Creates only an owner-reviewable schedule draft from a user turn.
    SchedulePlanning,
    /// Reads schedule state within this session's existing owner/device scope.
    ScheduleQuery,
    /// Proposes a long-running goal for owner approval; it cannot start work.
    GoalOpenPlanning,
    /// Ends one claimed long-running goal segment. No device action or grant.
    GoalControl,
    /// Explicitly creates, adjusts, or cancels a child; completion origins cannot do this.
    SubAgentControl,
    /// Reads current child state or result, without device authority.
    SubAgentQuery,
    /// Registers a durable dependency wait and releases the main turn lease.
    SubAgentWait,
    /// Publishes status for the current delegated request.
    SubAgentReport,
    /// Loads compiled first-party instructions, without granting tool authority.
    SkillLoading,
    /// Proposes a personal skill for review from an owner-directed turn. It
    /// stores nothing usable until the AI reviewer or the owner approves it.
    SkillAuthoring,
}

/// A model-facing tool, its optional device grant, and its effect. Internal data
/// tools are additionally gated by the original agent data scope.
#[derive(Debug, Clone)]
pub struct RegisteredTool {
    pub spec: ToolSpec,
    pub required_device_capability: Option<Capability>,
    pub effect: ToolEffect,
}

impl ToolEffect {
    pub(crate) fn from_capability_effect(
        effect: desk_agent_protocol::capability_provider::CapabilityEffect,
    ) -> Self {
        if effect.is_side_effecting() {
            Self::Mutating
        } else {
            Self::ReadOnly
        }
    }

    #[cfg(test)]
    pub fn requires_device_capability(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Mutating)
    }
}

impl RegisteredTool {
    pub fn has_device_capability(&self, granted: &[Capability]) -> bool {
        self.required_device_capability
            .is_some_and(|capability| granted.contains(&capability))
    }

    /// The tool's model-facing name.
    pub fn name(&self) -> &str {
        &self.spec.name
    }
}

/// Whether a single tool is exposed under the given scope, execution state, and
/// trigger origin. Requires the granted capability and — for a mutating tool —
/// a turn origin that may start a new mutation (an automation turn
/// may not, so completions cannot self-trigger an unbounded execution chain).
pub fn is_exposed(
    tool: &RegisteredTool,
    scope: &AgentScope,
    execution_state: &ExecutionState,
    origin: TriggerOrigin,
) -> bool {
    exposure_block_reason(tool, scope, execution_state, origin).is_none()
}

/// Stable server-side reason for the scope/state exposure gate.
pub fn exposure_block_reason(
    tool: &RegisteredTool,
    scope: &AgentScope,
    execution_state: &ExecutionState,
    origin: TriggerOrigin,
) -> Option<&'static str> {
    if tool.effect == ToolEffect::SubAgentControl {
        return (!origin.allows_new_mutation())
            .then_some("trigger_origin_disallows_delegation_control");
    }
    if matches!(
        tool.effect,
        ToolEffect::SubAgentQuery | ToolEffect::SubAgentWait | ToolEffect::SubAgentReport
    ) {
        return matches!(
            origin,
            TriggerOrigin::ExecCompletion | TriggerOrigin::WorkCompletion { .. }
        )
        .then_some("command_completion_has_no_tools");
    }
    // The wait tool operates on the session's own task, not the device: it needs no
    // capability grant and is offered only while there is a task to wait on. A
    // running background command is a resident service, not something to wait on.
    if tool.effect == ToolEffect::WaitTask {
        return execution_state
            .awaited_tasks()
            .is_empty()
            .then_some("no_pending_task");
    }
    if tool.effect == ToolEffect::TaskControl {
        return execution_state
            .tasks()
            .is_empty()
            .then_some("no_command_task");
    }
    if matches!(
        tool.effect,
        ToolEffect::RunProjection | ToolEffect::ActionPreview
    ) {
        return None;
    }
    if matches!(
        tool.effect,
        ToolEffect::ExternalRead | ToolEffect::ExternalWrite
    ) {
        return matches!(
            origin,
            TriggerOrigin::ExecCompletion | TriggerOrigin::WorkCompletion { .. }
        )
        .then_some("command_completion_has_no_tools");
    }
    if tool.effect == ToolEffect::OwnerQuestion {
        return (!matches!(
            origin,
            TriggerOrigin::User | TriggerOrigin::GoalContinuation
        ))
        .then_some("owner_question_requires_interactive_work");
    }
    if tool.effect == ToolEffect::GoalControl {
        return (origin != TriggerOrigin::GoalContinuation).then_some("not_a_goal_segment");
    }
    if tool.effect == ToolEffect::GoalOpenPlanning {
        return (origin != TriggerOrigin::User).then_some("trigger_origin_disallows_planning");
    }
    if matches!(
        tool.effect,
        ToolEffect::CapabilityDiscovery | ToolEffect::SkillLoading
    ) {
        return None;
    }
    if tool.effect == ToolEffect::ConversationHistory {
        return None;
    }
    if matches!(
        tool.effect,
        ToolEffect::MemoryQuery | ToolEffect::MemoryWrite | ToolEffect::AgentHistory
    ) {
        // A child request uses the owner data frozen for it; the session's
        // own scope decides whether it has any.
        return (!matches!(
            origin,
            TriggerOrigin::User
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
                | TriggerOrigin::WorkContinuation
                | TriggerOrigin::GoalContinuation
                | TriggerOrigin::ScheduledTask
                | TriggerOrigin::ScheduledContinuation
                | TriggerOrigin::SubAgentCompletion
                | TriggerOrigin::SubAgentMailbox
        ))
        .then_some("trigger_origin_has_no_agent_data_scope");
    }
    if matches!(
        tool.effect,
        ToolEffect::SchedulePlanning | ToolEffect::SkillAuthoring
    ) {
        // A scheduled conversation run may end its own task, never plan one.
        return (!matches!(origin, TriggerOrigin::User | TriggerOrigin::SubAgentMailbox)
            && !(origin == TriggerOrigin::ScheduledContinuation
                && tool.name() == crate::tool_names::SCHEDULE_CANCEL))
            .then_some("trigger_origin_disallows_planning");
    }
    if tool.effect == ToolEffect::ScheduleQuery {
        return (!matches!(
            origin,
            TriggerOrigin::User
                | TriggerOrigin::SubAgentMailbox
                | TriggerOrigin::PermissionDecision
                | TriggerOrigin::ProposalDecision
                | TriggerOrigin::SubAgentCompletion
                | TriggerOrigin::ScheduledContinuation
        ))
        .then_some("trigger_origin_disallows_schedule_query");
    }
    if tool.effect == ToolEffect::DirectoryPlanning {
        return (!origin.allows_new_mutation()).then_some("trigger_origin_disallows_mutation");
    }
    if tool
        .required_device_capability
        .is_none_or(|capability| !scope.granted.contains(&capability))
    {
        return Some("missing_scope_capability");
    }
    if tool.effect == ToolEffect::Mutating && !origin.allows_new_mutation() {
        return Some("trigger_origin_disallows_mutation");
    }
    None
}

/// The registered tools exposed for a turn (server-authoritative). Used to build
/// the tool list advertised to the model and to validate a returned tool call.
pub fn exposed_tools<'a>(
    registry: &'a [RegisteredTool],
    scope: &AgentScope,
    execution_state: &ExecutionState,
    origin: TriggerOrigin,
) -> Vec<&'a RegisteredTool> {
    registry
        .iter()
        .filter(|t| is_exposed(t, scope, execution_state, origin))
        .collect()
}

/// Look up an exposed tool by the name the model used. Returns `None` if the name
/// is unknown **or** the tool is not exposed under the current scope/state/origin —
/// so a model that names a tool it was never shown is rejected uniformly.
pub fn lookup_exposed<'a>(
    registry: &'a [RegisteredTool],
    name: &str,
    scope: &AgentScope,
    execution_state: &ExecutionState,
    origin: TriggerOrigin,
) -> Option<&'a RegisteredTool> {
    registry
        .iter()
        .find(|t| t.name() == name && is_exposed(t, scope, execution_state, origin))
}

/// Role filtering is identical at advertisement and final dispatch. Role comes
/// from a trusted persisted session and cannot be changed by model arguments.
pub fn exposed_for_session<'a>(
    registry: &'a [RegisteredTool],
    session: &crate::session::PersistedAgentSession,
) -> Vec<&'a RegisteredTool> {
    registry
        .iter()
        .filter(|tool| {
            (is_exposed(
                tool,
                &session.scope_snapshot,
                &session.execution_state,
                session.trigger_origin,
            ) || (tool.effect == ToolEffect::GoalOpenPlanning
                && crate::owner_question::planning_reply(session))
                || owner_request_tool(tool, session)
                || crate::wait_tools::reads_finished_task(tool, session))
                && available_to_session(tool, session)
        })
        .collect()
}

pub fn lookup_for_session<'a>(
    registry: &'a [RegisteredTool],
    name: &str,
    session: &crate::session::PersistedAgentSession,
) -> Option<&'a RegisteredTool> {
    let selected_command = name == crate::command_confirmation::COMMAND_TOOL
        && crate::request_devices::selected_command_turn(session);
    registry
        .iter()
        .find(|tool| {
            tool.name() == name
                && ((tool.effect == ToolEffect::GoalOpenPlanning
                    && crate::owner_question::planning_reply(session))
                    || crate::request_devices::is_selected_read_tool(tool, session)
                    || crate::request_devices::is_selected_action_tool(tool, session)
                    || (selected_command
                        && tool.effect == ToolEffect::Mutating
                        && tool
                            .spec
                            .parameters_schema
                            .pointer("/properties/target_ref")
                            .is_some())
                    || owner_request_tool(tool, session)
                    || crate::wait_tools::reads_finished_task(tool, session)
                    || is_exposed(
                        tool,
                        &session.scope_snapshot,
                        &session.execution_state,
                        session.trigger_origin,
                    ))
        })
        .filter(|tool| available_to_session(tool, session))
}

/// Tools of the owner's input turn that every turn of the owner's own
/// request shares; their availability to the session is checked as usual.
fn owner_request_tool(
    tool: &RegisteredTool,
    session: &crate::session::PersistedAgentSession,
) -> bool {
    matches!(
        tool.effect,
        ToolEffect::SchedulePlanning
            | ToolEffect::ScheduleQuery
            | ToolEffect::SkillAuthoring
            | ToolEffect::OwnerQuestion
    ) && session.owner_request_turn()
}

fn available_to_session(
    tool: &RegisteredTool,
    session: &crate::session::PersistedAgentSession,
) -> bool {
    session.agent_role.allows_effect(tool.effect)
        && (tool.name() != crate::tool_names::SKILL_PROPOSE
            || crate::skills::authoring::can_author(session))
        && (tool.effect != ToolEffect::OwnerQuestion || crate::owner_question::available(session))
        && crate::ai_agent::data_tools::session_allows(tool, session)
        && crate::subagent::tools::available_for_session(tool.name(), session)
        && (!matches!(
            tool.effect,
            ToolEffect::SchedulePlanning | ToolEffect::SkillAuthoring
        ) || session.owner_direct_planning()
            || (tool.name() == crate::tool_names::SCHEDULE_CANCEL
                && session.scheduled_self_management()))
        && (tool.effect != ToolEffect::ScheduleQuery
            || !session.agent_role.is_main()
            || session.owner_direct_planning()
            || session.scheduled_self_management())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, cap: Capability, effect: ToolEffect) -> RegisteredTool {
        RegisteredTool {
            spec: ToolSpec {
                name: name.into(),
                description: "t".into(),
                parameters_schema: json!({"type":"object"}),
            },
            required_device_capability: effect.requires_device_capability().then_some(cap),
            effect,
        }
    }

    fn scope(granted: &[Capability]) -> AgentScope {
        AgentScope {
            granted: granted.to_vec(),
            expires_at: None,
            policy_name: None,
        }
    }

    fn registry() -> Vec<RegisteredTool> {
        vec![
            tool(
                "file_read",
                Capability::SystemReadContainerLogs,
                ToolEffect::ReadOnly,
            ),
            tool("sysinfo", Capability::SystemReadInfo, ToolEffect::ReadOnly),
            tool(
                "file_write",
                Capability::SystemReadContainerLogs,
                ToolEffect::Mutating,
            ),
        ]
    }

    /// Only tools whose required capability is granted are exposed; an ungranted
    /// capability hides its tool.
    #[test]
    fn exposure_requires_granted_capability() {
        let reg = registry();
        let s = scope(&[Capability::SystemReadInfo]);
        let names: Vec<_> = exposed_tools(&reg, &s, &ExecutionState::None, TriggerOrigin::User)
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(names, vec!["sysinfo"]);
    }

    /// A mutating tool is exposed exactly when its own capability is granted;
    /// withholding the command capability leaves the other tools untouched.
    #[test]
    fn mutating_tool_exposure_follows_its_capability() {
        let reg = registry();
        let names = |granted: &[Capability]| -> Vec<String> {
            exposed_tools(
                &reg,
                &scope(granted),
                &ExecutionState::None,
                TriggerOrigin::User,
            )
            .iter()
            .map(|t| t.name().to_string())
            .collect()
        };

        assert_eq!(names(&[Capability::SystemReadInfo]), vec!["sysinfo"]);
        assert_eq!(
            names(&[
                Capability::SystemReadInfo,
                Capability::SystemReadContainerLogs
            ]),
            vec!["file_read", "sysinfo", "file_write"]
        );
    }

    /// A failed receipt does not revoke existing read or mutation permissions.
    #[test]
    fn outcome_unknown_keeps_authorized_mutations_and_reads() {
        let reg = registry();
        let s = scope(&[
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
        ]);
        let unknown = ExecutionState::OutcomeUnknown {
            action: crate::session::ActionIdentity::agent_exec(1, "x", "e"),
            placeholder_message_id: "p".into(),
            since: "t".into(),
        };
        let names: Vec<_> = exposed_tools(&reg, &s, &unknown, TriggerOrigin::User)
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(names.contains(&"file_read".to_string()));
        assert!(
            names.contains(&"file_write".to_string()),
            "prior failure does not revoke mutation authority"
        );
    }

    /// The wait tool is exposed only while a task is in flight, needs no capability
    /// grant, and is hidden once there is nothing to wait on.
    #[test]
    fn wait_task_exposed_only_with_an_in_flight_task() {
        // An empty scope (no capabilities) — the wait tool ignores it.
        let s = scope(&[]);
        let reg = vec![tool(
            "background_wait_task",
            Capability::SystemReadInfo,
            ToolEffect::WaitTask,
        )];

        // No task in flight: hidden.
        assert!(exposed_tools(&reg, &s, &ExecutionState::None, TriggerOrigin::User).is_empty());

        // A dispatched background task: exposed despite the empty scope.
        let executing = ExecutionState::Executing {
            action: crate::session::ActionIdentity::agent_exec(1, "exec_x", "e"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
        let names: Vec<_> = exposed_tools(&reg, &s, &executing, TriggerOrigin::User)
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(names, vec!["background_wait_task"]);

        // An interrupted turn with no recoverable identity: nothing to wait on.
        let interrupted = ExecutionState::Interrupted { since: "t".into() };
        assert!(exposed_tools(&reg, &s, &interrupted, TriggerOrigin::User).is_empty());
    }

    /// A running background command is a service: it offers the task-control
    /// tools, even to a turn that may not start a mutation, but nothing to wait
    /// on. A foreground task next to it is still waited for.
    #[test]
    fn background_services_offer_task_control_but_no_wait() {
        use desk_agent_protocol::exec::ExecRunMode;
        let s = scope(&[]);
        let reg = vec![
            tool(
                "background_wait_task",
                Capability::SystemReadInfo,
                ToolEffect::WaitTask,
            ),
            tool(
                "command_stop",
                Capability::SystemReadInfo,
                ToolEffect::TaskControl,
            ),
        ];
        let names = |state: &ExecutionState, origin| {
            exposed_tools(&reg, &s, state, origin)
                .iter()
                .map(|t| t.name().to_string())
                .collect::<Vec<_>>()
        };
        assert!(names(&ExecutionState::None, TriggerOrigin::User).is_empty());
        let service = ExecutionState::Executing {
            action: crate::session::ActionIdentity::agent_exec(1, "exec_s", "e1"),
            run_mode: ExecRunMode::Background,
        };
        assert_eq!(names(&service, TriggerOrigin::User), vec!["command_stop"]);
        assert!(
            !TriggerOrigin::WorkCompletion {
                kind: crate::session::WorkKind::AgentExec
            }
            .allows_new_mutation()
        );
        assert_eq!(
            names(
                &service,
                TriggerOrigin::WorkCompletion {
                    kind: crate::session::WorkKind::AgentExec
                }
            ),
            vec!["command_stop"]
        );
        let mut mixed = service.clone();
        mixed.insert(ExecutionState::Executing {
            action: crate::session::ActionIdentity::agent_exec(2, "exec_f", "e2"),
            run_mode: ExecRunMode::Foreground,
        });
        assert_eq!(
            names(&mixed, TriggerOrigin::User),
            vec!["background_wait_task", "command_stop"]
        );
    }

    /// `lookup_exposed` rejects a tool the model was never shown (unknown name or
    /// not exposed), preventing a model from invoking an out-of-scope tool.
    #[test]
    fn lookup_rejects_unexposed_tool() {
        let reg = registry();
        let s = scope(&[Capability::SystemReadInfo]);
        assert!(
            lookup_exposed(
                &reg,
                "sysinfo",
                &s,
                &ExecutionState::None,
                TriggerOrigin::User
            )
            .is_some()
        );
        // file_read needs ContainerLogs, which is not granted here.
        assert!(
            lookup_exposed(
                &reg,
                "file_read",
                &s,
                &ExecutionState::None,
                TriggerOrigin::User
            )
            .is_none()
        );
        // Unknown name.
        assert!(
            lookup_exposed(&reg, "nope", &s, &ExecutionState::None, TriggerOrigin::User).is_none()
        );
    }

    /// A work continuation enters the ordinary mutation path: the tool is offered
    /// under the same scope a user turn gets, and grants still decide execution.
    #[test]
    fn work_continuation_keeps_mutating_tools() {
        let reg = registry();
        let s = scope(&[
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
        ]);
        assert!(
            lookup_exposed(
                &reg,
                "file_write",
                &s,
                &ExecutionState::None,
                TriggerOrigin::WorkContinuation
            )
            .is_some()
        );
    }

    /// An automation turn ([`TriggerOrigin::ExecCompletion`]) never sees a mutating
    /// tool — even with the capability granted, a permissive mode, and a clean
    /// execution state — so a completion cannot self-trigger a new command. Read
    /// tools stay available so the automation turn can still inspect the result.
    #[test]
    fn automation_origin_hides_mutating_keeps_read() {
        let reg = registry();
        let s = scope(&[
            Capability::SystemReadInfo,
            Capability::SystemReadContainerLogs,
        ]);

        // A user turn under the same scope/state does expose the mutating tool.
        assert!(
            lookup_exposed(
                &reg,
                "file_write",
                &s,
                &ExecutionState::None,
                TriggerOrigin::User
            )
            .is_some()
        );

        // The automation turn hides it while keeping reads.
        let names: Vec<_> = exposed_tools(
            &reg,
            &s,
            &ExecutionState::None,
            TriggerOrigin::ExecCompletion,
        )
        .iter()
        .map(|t| t.name().to_string())
        .collect();
        assert!(names.contains(&"file_read".to_string()));
        assert!(names.contains(&"sysinfo".to_string()));
        assert!(
            !names.contains(&"file_write".to_string()),
            "an automation turn must not be offered a mutating tool"
        );
        // And a direct call to the hidden tool is rejected uniformly.
        assert!(
            lookup_exposed(
                &reg,
                "file_write",
                &s,
                &ExecutionState::None,
                TriggerOrigin::ExecCompletion
            )
            .is_none()
        );
    }
}
