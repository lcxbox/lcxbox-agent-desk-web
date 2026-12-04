//! Selected-device commands that need no approval run through the shared
//! loop without a permission request.
use super::*;
use crate::command_confirmation::{CommandAuthority, CommandPolicyContext, test_policy};
use crate::seam::ExecCompletion;
use crate::session::AgentSessionSurface;
use desk_agent_protocol::exec::ApprovalExemption;
use std::cell::Cell;

/// Saves every snapshot as storage holds it.
#[derive(Default)]
struct Store(RefCell<Vec<String>>);

impl Store {
    fn reopened(&self, index: usize) -> PersistedAgentSession {
        PersistedAgentSession::decode_json(&self.0.borrow()[index]).unwrap()
    }

    fn last(&self) -> PersistedAgentSession {
        self.reopened(self.0.borrow().len() - 1)
    }
}

#[async_trait(?Send)]
impl SessionSeam for Store {
    async fn claim_turn(&self, _: ClaimTurnParams) -> Result<PersistedAgentSession, ClaimError> {
        unreachable!()
    }

    async fn save(&self, held: &mut PersistedAgentSession) -> Result<(), AgentError> {
        held.version += 1;
        self.0
            .borrow_mut()
            .push(held.encode_json_for_storage().unwrap());
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Executed,
    Failed,
    Dispatched,
    Unknown,
    HostError,
}

struct CommandTools<'a> {
    store: &'a Store,
    policy: CommandPolicyContext,
    outcome: Outcome,
    policy_reads: Cell<usize>,
    authorities: RefCell<Vec<CommandAuthority>>,
    unselected: Cell<usize>,
}

impl<'a> CommandTools<'a> {
    fn new(store: &'a Store, outcome: Outcome) -> Self {
        Self {
            store,
            policy: test_policy(),
            outcome,
            policy_reads: Cell::new(0),
            authorities: RefCell::new(Vec::new()),
            unselected: Cell::new(0),
        }
    }
}

fn output(text: &str) -> ToolRunOutput {
    ToolRunOutput {
        format: crate::seam::ToolOutputFormat::Text,
        content: text.into(),
        image_data_url: None,
        document_preview: None,
    }
}

#[async_trait(?Send)]
impl ToolSeam for CommandTools<'_> {
    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        unreachable!()
    }

    async fn selected_command_policy(
        &self,
        _: &PersistedAgentSession,
        target_ref: &str,
    ) -> Result<CommandPolicyContext, AgentError> {
        assert_eq!(target_ref, "device-1");
        self.policy_reads.set(self.policy_reads.get() + 1);
        Ok(self.policy.clone())
    }

    async fn confirm_and_exec(
        &self,
        _: &ToolCall,
        _: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.unselected.set(self.unselected.get() + 1);
        Ok(ExecOutcome::Rejected { reason: None })
    }

    async fn execute_selected_command(
        &self,
        call: &ToolCall,
        _: &ExecContext,
        version: Option<&crate::action_version::ActionVersion>,
        _: &CommandPolicyContext,
        authority: &CommandAuthority,
    ) -> ExecCompletion {
        // The dispatch save is already durable: an exempt call carries its
        // record, an approved one has none.
        let saved = self.store.last();
        assert_eq!(saved.turn_state, TurnState::AwaitingApproval);
        assert_eq!(
            saved.command_exemption(&call.id).is_some(),
            authority.exemption().is_some()
        );
        assert_eq!(version.unwrap().tool_call_id, call.id);
        self.authorities.borrow_mut().push(authority.clone());
        let identity = || {
            crate::session::ActionIdentity::agent_exec(
                7,
                "server-call",
                format!("generation-{}", call.id),
            )
        };
        let outcome = match self.outcome {
            Outcome::Executed => Ok(ExecOutcome::Executed {
                output: output("CONTAINER ID"),
                event_id: None,
                data_envelope: None,
            }),
            Outcome::Failed => Ok(ExecOutcome::Failed {
                output: output("exit 1"),
                event_id: None,
                data_envelope: None,
            }),
            Outcome::Dispatched => Ok(ExecOutcome::Dispatched(identity())),
            Outcome::Unknown => Ok(ExecOutcome::Unknown(identity())),
            Outcome::HostError => Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "host failed after the save".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            }),
        };
        ExecCompletion {
            outcome,
            version_advance: None,
        }
    }
}

#[derive(Default)]
struct Events {
    started: Vec<String>,
    awaiting: Vec<String>,
}

impl TurnSink for Events {
    fn on_text_delta(&mut self, _: &str) {}

    fn on_tool_started(&mut self, _: &str, call_id: &str, _: &str) {
        self.started.push(call_id.into());
    }

    fn on_awaiting_approval(&mut self, _: &str, call_id: &str, _: &str) {
        self.awaiting.push(call_id.into());
    }
}

fn command(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "exec_command".into(),
        arguments_json: serde_json::json!({
            "target_ref": "device-1",
            "shell": "bash",
            "command": command,
            "timeout_ms": 10000,
        })
        .to_string(),
    }
}

fn selected_session(calls: &[&ToolCall]) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new("conv", "1", "", 1, exec_scope(), "now");
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.focus_epoch.input_revision = 1;
    session.capability_disclosure.focus_input_revision = 1;
    session
        .bind_agent_request_targets(vec!["device-1".into()])
        .unwrap();
    session.turn_state = TurnState::Running;
    session.current_turn_id = Some("turn".into());
    session.lease_token = 1;
    session.conversation.push(ChatMessage::agent_tool_calls(
        "step",
        "",
        calls
            .iter()
            .map(|call| ToolCallRef {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            })
            .collect(),
    ));
    session
}

async fn run(
    tools: &CommandTools<'_>,
    session: &mut PersistedAgentSession,
    call: &ToolCall,
    events: &mut Events,
) -> (
    Result<Option<LoopOutcome>, AgentError>,
    Option<crate::agent_loop::GrantRequired>,
) {
    let model = ScriptModel {
        turns: RefCell::new([].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let dummy = MemSession::default();
    let clock = || "now".into();
    let mut deps = deps(&dummy, &model, tools, &[], &clock);
    deps.session_seam = tools.store;
    let mut grant_required = None;
    let mut minted = 0;
    let result = run_mutating(
        &deps,
        session,
        "turn",
        call,
        &[],
        &mut || {
            minted += 1;
            format!("minted-{}-{minted}", call.id)
        },
        &mut None,
        &mut grant_required,
        events,
        &crate::model_observability::tool::ToolObservation::default(),
    )
    .await;
    (result, grant_required)
}

#[tokio::test]
async fn a_template_command_runs_exempt_without_a_permission_request() {
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let call = command("c1", "docker ps");
    let mut session = selected_session(&[&call]);
    let mut events = Events::default();
    let (result, grant_required) = run(&tools, &mut session, &call, &mut events).await;
    result.unwrap();
    assert!(grant_required.is_none());
    let authorities = tools.authorities.borrow();
    let [
        CommandAuthority::Exempt {
            confirmation,
            exemption,
        },
    ] = authorities.as_slice()
    else {
        panic!("the seam receives the exemption: {authorities:?}")
    };
    assert_eq!(*exemption, ApprovalExemption::CommandTemplate);
    assert_eq!(confirmation.plan.template_id, "docker_ps");
    assert_eq!(tools.policy_reads.get(), 1);
    // Shown as started, never as awaiting approval.
    assert_eq!(events.awaiting, Vec::<String>::new());
    assert_eq!(events.started, ["c1"]);
    // The dispatch save held the record; the save of the result dropped it.
    assert!(store.reopened(0).command_exemption("c1").is_some());
    let last = store.last();
    assert!(last.permission_requests.is_empty());
    assert!(last.command_exemptions.is_empty());
    assert!(
        last.conversation
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("c1"))
    );
}

#[tokio::test]
async fn every_closing_result_drops_the_record_and_a_host_error_keeps_it() {
    for outcome in [Outcome::Failed, Outcome::Dispatched, Outcome::Unknown] {
        let store = Store::default();
        let tools = CommandTools::new(&store, outcome);
        let call = command("c1", "docker ps");
        let mut session = selected_session(&[&call]);
        run(&tools, &mut session, &call, &mut Events::default())
            .await
            .0
            .unwrap();
        assert!(store.reopened(0).command_exemption("c1").is_some());
        let last = store.last();
        assert!(last.command_exemptions.is_empty());
        assert!(
            last.conversation
                .iter()
                .any(|message| message.tool_call_id.as_deref() == Some("c1"))
        );
    }
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::HostError);
    let call = command("c1", "docker ps");
    let mut session = selected_session(&[&call]);
    let (result, _) = run(&tools, &mut session, &call, &mut Events::default()).await;
    assert_eq!(result.unwrap_err().message, "host failed after the save");
    // No result yet: the record stays until recovery writes one.
    let mut kept = store.last();
    assert!(kept.command_exemption("c1").is_some());
    kept.conversation.push(ChatMessage::tool_result(
        "recovered",
        "c1",
        String::from("not executed"),
    ));
    let stored =
        PersistedAgentSession::decode_json(&kept.encode_json_for_storage().unwrap()).unwrap();
    assert!(stored.command_exemptions.is_empty());
}

#[tokio::test]
async fn a_recorded_call_reuses_its_frozen_plan_after_the_template_is_gone() {
    let store = Store::default();
    let mut tools = CommandTools::new(&store, Outcome::Executed);
    let template = desk_agent_protocol::command_template::SyncedCommandTemplate {
        template_id: "platform_ps".into(),
        argv: vec!["ps".into(), "-ef".into()],
        effect: desk_agent_protocol::exec::ExecEffect::ReadOnly,
        containment: Default::default(),
    };
    let call = command("c1", "ps -ef");
    let mut session = selected_session(&[&call]);
    let mut with_template = test_policy();
    with_template.operator_templates = vec![template];
    let (_, canonical) = crate::request_devices::command_input(&call, true).unwrap();
    let frozen = with_template.prepare(&canonical, 1).unwrap();
    session.record_command_exemption("c1", ApprovalExemption::CommandTemplate, &frozen);
    // The current policy no longer has the template: a fresh judgement would
    // need approval, the recorded call does not.
    tools.policy = test_policy();
    let mut events = Events::default();
    let (result, grant_required) = run(&tools, &mut session, &call, &mut events).await;
    result.unwrap();
    assert!(grant_required.is_none());
    assert_eq!(
        tools.authorities.borrow().as_slice(),
        [CommandAuthority::Exempt {
            confirmation: Box::new(frozen),
            exemption: ApprovalExemption::CommandTemplate,
        }]
    );
    assert!(events.awaiting.is_empty());
    assert!(store.last().permission_requests.is_empty());
}

#[tokio::test]
async fn a_free_command_becomes_a_proposal_under_the_policy_it_was_judged_with() {
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let template = command("t1", "docker ps");
    let free = command("f1", "df -h");
    let mut session = selected_session(&[&template, &free]);
    // Template first: it runs; the free command then needs a proposal.
    run(&tools, &mut session, &template, &mut Events::default())
        .await
        .0
        .unwrap();
    let (result, grant_required) = run(&tools, &mut session, &free, &mut Events::default()).await;
    assert!(result.unwrap().is_none());
    let required = grant_required.expect("the free command is proposed");
    assert!(!required.input_mismatch);
    let policy = required.command_policy.expect("the judged policy");
    assert_eq!(tools.authorities.borrow().len(), 1);
    assert_eq!(tools.policy_reads.get(), 2);
    // The proposal prepares its card with that policy and reads none again.
    struct NoPolicy;
    #[async_trait(?Send)]
    impl ToolSeam for NoPolicy {
        async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
            unreachable!()
        }
        async fn selected_command_policy(
            &self,
            _: &PersistedAgentSession,
            _: &str,
        ) -> Result<CommandPolicyContext, AgentError> {
            panic!("the proposal must not read the policy again")
        }
    }
    let providers = crate::ai_agent::ai_agent_provider_registry();
    let planning = crate::permission_tools::synthesize_request_call(
        &free,
        &providers,
        &session.conversation,
        crate::permission_tools::DEFAULT_APPLICATION_SCOPE_USES,
    )
    .unwrap();
    let request = crate::request_devices::plan_device_permission_with(
        &NoPolicy,
        Some(&providers),
        Some(desk_agent_protocol::capability_provider::ProductSurface::OssPersonalOwner),
        &session,
        &[],
        &[],
        &planning,
        "request",
        "now",
        Some(&policy),
    )
    .await
    .unwrap()
    .unwrap();
    let (_, canonical) = crate::request_devices::command_input(&free, true).unwrap();
    assert_eq!(
        request.exact_command(),
        Some(&policy.prepare(&canonical, 1).unwrap())
    );
    // Free command first: it is proposed before the template, which then
    // still runs exempt under its own id.
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let mut session = selected_session(&[&free, &template]);
    let (_, required) = run(&tools, &mut session, &free, &mut Events::default()).await;
    assert!(required.is_some());
    run(&tools, &mut session, &template, &mut Events::default())
        .await
        .0
        .unwrap();
    assert!(matches!(
        tools.authorities.borrow().as_slice(),
        [CommandAuthority::Exempt { .. }]
    ));
    assert!(store.reopened(0).command_exemption("t1").is_some());
}

#[tokio::test]
async fn a_command_carrying_a_secret_is_never_exempt() {
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let call = command(
        "c1",
        "docker ps --filter \"name=<secret:abcdefghijklmnop>\"",
    );
    let mut session = selected_session(&[&call]);
    let mut events = Events::default();
    let (result, grant_required) = run(&tools, &mut session, &call, &mut events).await;
    assert!(result.unwrap().is_none());
    assert!(
        grant_required.is_some(),
        "the command is proposed for review"
    );
    assert!(tools.authorities.borrow().is_empty());
    assert!(session.command_exemptions.is_empty());
    assert!(events.started.is_empty());
}

#[tokio::test]
async fn a_closed_call_id_gets_no_record_and_is_not_dispatched() {
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let call = command("c1", "docker ps");
    let mut session = selected_session(&[&call]);
    // A later message reuses the id; a result after it closes that call
    // too. A reused id without its own result is an open call of its turn.
    session.conversation.push(ChatMessage::agent_tool_calls(
        "again",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    ));
    session.conversation.push(ChatMessage::tool_result(
        "earlier",
        "c1",
        String::from("done"),
    ));
    let (result, _) = run(&tools, &mut session, &call, &mut Events::default()).await;
    assert!(result.is_err());
    assert!(tools.authorities.borrow().is_empty());
    assert!(session.command_exemptions.is_empty());
    assert!(store.last().command_exemptions.is_empty());
}

#[tokio::test]
async fn a_scheduled_run_never_takes_the_exempt_entry() {
    let store = Store::default();
    let tools = CommandTools::new(&store, Outcome::Executed);
    let call = command("c1", "docker ps");
    let mut session = selected_session(&[&call]);
    session.trigger_origin = crate::session::TriggerOrigin::ScheduledTask;
    let _ = run(&tools, &mut session, &call, &mut Events::default()).await;
    assert!(tools.authorities.borrow().is_empty());
    assert_eq!(tools.policy_reads.get(), 0);
    assert!(session.command_exemptions.is_empty());
}

#[tokio::test]
async fn every_session_source_runs_a_template_command_exempt() {
    use crate::session::TriggerOrigin;
    use crate::subagent::{AgentRole, SubAgentIdentity};
    let subagent = |issue: bool| AgentRole::SubAgent {
        identity: Box::new(SubAgentIdentity {
            subagent_id: "subagent-1".into(),
            root_conversation_id: "root".into(),
            workbench_id: None,
            issue_source: issue.then(|| Box::new(issue_source())),
        }),
    };
    for (name, origin, role) in [
        (
            "issue subscription",
            TriggerOrigin::IssueSubscription,
            AgentRole::Main,
        ),
        (
            "scheduled continuation",
            TriggerOrigin::ScheduledContinuation,
            AgentRole::Main,
        ),
        ("subagent", TriggerOrigin::User, subagent(false)),
        ("issue subagent", TriggerOrigin::User, subagent(true)),
    ] {
        let store = Store::default();
        let tools = CommandTools::new(&store, Outcome::Executed);
        let call = command("c1", "docker ps");
        let mut session = selected_session(&[&call]);
        session.trigger_origin = origin;
        session.agent_role = role;
        let mut events = Events::default();
        let (result, grant_required) = run(&tools, &mut session, &call, &mut events).await;
        result.unwrap();
        assert!(grant_required.is_none(), "{name}");
        assert!(
            matches!(
                tools.authorities.borrow().as_slice(),
                [CommandAuthority::Exempt { .. }]
            ),
            "{name}"
        );
        assert!(events.awaiting.is_empty(), "{name}");
        let last = store.last();
        assert!(last.permission_requests.is_empty(), "{name}");
        assert!(last.command_exemptions.is_empty(), "{name}");
    }
}

/// A well-formed issue work source; nothing in the store admits it.
fn issue_source() -> crate::issue_authority::IssueWorkSource {
    use crate::native_ids::{Kind, stable};
    crate::issue_authority::IssueWorkSource {
        reference: crate::issue_authority::IssueSourceRef {
            authorization_id: stable(Kind::IssueAdmission, &"admission"),
            subscription_revision: 1,
            tool_ref: "issue".into(),
        },
        subscription_id: stable(Kind::IssueSubscription, &"subscription"),
        work_id: stable(Kind::IssueWork, &"work"),
        request_id: stable(Kind::AgentMainRequest, &"request"),
        workbench_id: "workbench".into(),
        work_kind: crate::issue_authority::IssueWorkKind::DeviceInvestigation,
    }
}
