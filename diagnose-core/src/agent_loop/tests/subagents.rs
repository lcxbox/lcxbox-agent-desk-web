use super::*;
use crate::goal::GoalUsage;
use crate::subagent::{
    mailbox::{ClaimedEntry, MailboxContent, MailboxPayload},
    reservation::{CallAdmission, CallLedger, DelegationCallKind, DelegationCallReservation},
    seam::{SubAgentSeam, ToolReceipt},
    tools::Operation,
    wait::{SubAgentWait, WaitTarget},
};

struct HealthyLease;
impl crate::seam::LeaseHeartbeat for HealthyLease {
    fn start(&self, _: String, _: u64) -> Box<dyn crate::seam::HeartbeatGuard> {
        Box::new(NoopHeartbeatGuard)
    }
    fn is_healthy(&self) -> bool {
        true
    }
}

/// A subagent store that records the operations it receives and commits
/// each receipt, like the hosts do.
struct SubAgentSessions {
    budget: super::delegation_budget::BudgetSessions,
    operations: RefCell<Vec<Operation>>,
}

impl SubAgentSessions {
    /// A subagent whose current turn was started by one assigned task.
    fn prepared() -> (Self, PersistedAgentSession) {
        let now = "2026-06-20T00:00:00Z";
        let mut child = PersistedAgentSession::subagent_for_test(
            "child",
            "actor",
            "device",
            "root",
            &[crate::dynamic_run::AgentInputTarget::fixed("device".into())],
        );
        let issuing = crate::model_message_labels::model_bound_user_message(
            "issuing".into(),
            "Investigate the disk alert".into(),
            super::scheduled_continuation::scheduled_policy().destination,
        )
        .unwrap();
        let input = crate::subagent::mailbox::subagent_input(
            "input-1",
            "child-turn",
            &[ClaimedEntry {
                id: 1,
                direction: crate::subagent::mailbox::MailboxDirection::ToSubAgent,
                subagent_id: "subagent".into(),
                subagent_name: "Disk checker".into(),
                payload: MailboxPayload {
                    content: MailboxContent::TaskAssigned {
                        task_id: "task-1".into(),
                        title: "Check the disk".into(),
                        details: "Find what fills /var".into(),
                        acceptance_criteria: vec!["Usage per directory".into()],
                    },
                    label: issuing.data_envelope.unwrap(),
                    read_context: None,
                },
            }],
        )
        .unwrap();
        child.begin_subagent_activation().unwrap();
        child.conversation.push(input);
        child
            .begin_turn("child-turn", None, None, 1, scope(), now)
            .unwrap();
        child.adopt_trigger(TriggerOrigin::SubAgentMailbox, "child-turn");
        let budget = super::delegation_budget::BudgetSessions::default();
        *budget.sessions.inner.borrow_mut() = Some(child.clone());
        (
            Self {
                budget,
                operations: RefCell::new(Vec::new()),
            },
            child,
        )
    }
}

#[async_trait(?Send)]
impl SessionSeam for SubAgentSessions {
    async fn read_attachment(
        &self,
        session: &PersistedAgentSession,
        id: &str,
        touch: bool,
    ) -> Result<crate::conversation_attachment::batch::PreparedAttachment, AgentError> {
        self.budget
            .sessions
            .read_attachment(session, id, touch)
            .await
    }
    async fn claim_turn(&self, _: ClaimTurnParams) -> Result<PersistedAgentSession, ClaimError> {
        panic!("a subagent turn keeps its mailbox claim");
    }
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.budget.save(session).await
    }
    async fn latest_input_revision(&self, id: &str) -> Result<Option<u64>, AgentError> {
        self.budget.sessions.latest_input_revision(id).await
    }
    fn subagents(&self, _: &PersistedAgentSession) -> Option<&dyn SubAgentSeam> {
        Some(self)
    }
    async fn reserve_delegation_call(
        &self,
        session: &PersistedAgentSession,
        id: &str,
        kind: DelegationCallKind,
        digest: &str,
        upper: GoalUsage,
        now: &str,
    ) -> Result<CallAdmission, AgentError> {
        self.budget
            .reserve_delegation_call(session, id, kind, digest, upper, now)
            .await
    }
    async fn settle_delegation_call(
        &self,
        receipt: &DelegationCallReservation,
        settlement: crate::seam::DelegationCallSettlement,
        now: &str,
    ) -> Result<(), AgentError> {
        self.budget
            .settle_delegation_call(receipt, settlement, now)
            .await
    }
}

#[async_trait(?Send)]
impl SubAgentSeam for SubAgentSessions {
    async fn execute(
        &self,
        session: &mut PersistedAgentSession,
        call: &ToolCall,
        operation: Operation,
        result_message_id: &str,
        _: &crate::model_observability::tool::ToolObservation,
    ) -> Result<ToolReceipt, AgentError> {
        // The issuing call's label, or the input's when the scripted model
        // left its output unlabelled.
        let issuing = crate::model_controls::caller(session, call)?
            .data_envelope
            .clone()
            .or_else(|| {
                session
                    .authorization_requirement()
                    .and_then(|message| message.data_envelope.clone())
            })
            .unwrap();
        let receipt = if let Operation::WaitDevice { target_ref } = &operation {
            let wait = SubAgentWait {
                wait_id: "wait-1".into(),
                tool_call_id: call.id.clone(),
                result_message_id: result_message_id.into(),
                target: WaitTarget::Device {
                    target_ref: target_ref.clone(),
                },
            };
            let receipt = crate::subagent::wait::pending_receipt(&wait, &call.name, &issuing)?;
            session.subagent_wait = Some(wait);
            receipt
        } else {
            let text = serde_json::json!({"task_id":"task-1","revision":2}).to_string();
            let mut receipt = ChatMessage::tool_result(result_message_id, &call.id, &text);
            receipt.tool_ok = Some(true);
            receipt.set_label(Some(crate::subagent::projection::envelope(
                result_message_id,
                &text,
                &call.name,
                std::slice::from_ref(&issuing),
            )?));
            receipt
        };
        let payload = serde_json::from_str(&receipt.text).unwrap();
        session.conversation.push(receipt);
        self.operations.borrow_mut().push(operation);
        self.save(session).await?;
        Ok(ToolReceipt {
            payload,
            result_message_id: result_message_id.into(),
        })
    }
}

fn runtime<'a>(
    sessions: &'a SubAgentSessions,
    model: &'a dyn ModelSeam,
    tools: &'a RecordingTools,
    registry: &'a [crate::registry::RegisteredTool],
    clock: &'a dyn Fn() -> String,
    heartbeat: &'a HealthyLease,
) -> LoopDeps<'a> {
    let mut runtime = deps(&sessions.budget.sessions, model, tools, registry, clock);
    runtime.session_seam = sessions;
    runtime.heartbeat = Some(heartbeat);
    runtime
}

#[tokio::test]
async fn a_mailbox_turn_runs_like_a_main_turn_on_its_activation_quota() {
    let (sessions, child) = SubAgentSessions::prepared();
    let script = ScriptModel {
        turns: RefCell::new([answer("Working on the disk check.")].into()),
        requests: Rc::new(RefCell::new(Vec::new())),
    };
    let model = super::scheduled_continuation::ScheduledModel(&script);
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let heartbeat = HealthyLease;
    let runtime = runtime(&sessions, &model, &tools, &[], &clock, &heartbeat);
    let outcome = run_preclaimed_subagent_turn(&runtime, child, &mut NullTurnSink)
        .await
        .unwrap();
    assert!(matches!(outcome, LoopOutcome::Answered(_)));
    assert_eq!(script.requests.borrow().len(), 1);
    let request = &script.requests.borrow()[0];
    // The main agent's assignment is the subagent's input, with the shared
    // subagent rules in its instructions.
    assert!(request.messages.iter().any(|message| {
        message.role == ChatRole::User && message.text.contains("Find what fills /var")
    }));
    assert!(request.messages.iter().any(|message| {
        message.role == ChatRole::System
            && message
                .text
                .contains("You are a persistent subagent of a main agent")
    }));
    // Every call is charged to the subagent's activation quota.
    assert!(sessions.budget.reservations.borrow().iter().all(|receipt| {
        matches!(&receipt.ledger, CallLedger::SubAgent { subagent_id, .. } if subagent_id == "subagent")
            && receipt.root_conversation_id == "root"
    }));
    // An answer does not end a task; only the task tool changes its state.
    assert!(sessions.operations.borrow().is_empty());
    let stored = sessions.budget.sessions.inner.borrow();
    assert_eq!(stored.as_ref().unwrap().turn_state, TurnState::Idle);
}

#[tokio::test]
async fn a_subagent_records_task_states_but_cannot_create_subagents_or_goals() {
    for forbidden in [
        crate::tool_names::SUBAGENT_MANAGE,
        crate::tool_names::GOAL_REQUEST,
    ] {
        let (sessions, child) = SubAgentSessions::prepared();
        let script = ScriptModel {
            turns: RefCell::new(
                [
                    tool_use("forbidden-call", forbidden),
                    tool_use_args(
                        "update-call",
                        crate::tool_names::SUBAGENT_REPORT,
                        r#"{"operation":"update_task","task_id":"task-1","state":"done","expected_revision":1,"summary":"/var/log uses 80%"}"#,
                    ),
                    answer("Task recorded."),
                ]
                .into(),
            ),
            requests: Rc::new(RefCell::new(Vec::new())),
        };
        let model = super::scheduled_continuation::ScheduledModel(&script);
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(Vec::new())),
            reply: "unused".into(),
        };
        let mut registry = crate::subagent::tools::registry();
        registry.extend(crate::goal_tools::open_registry());
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let heartbeat = HealthyLease;
        let runtime = runtime(&sessions, &model, &tools, &registry, &clock, &heartbeat);
        run_preclaimed_subagent_turn(&runtime, child, &mut NullTurnSink)
            .await
            .unwrap();
        for request in script.requests.borrow().iter() {
            let names: Vec<_> = request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            assert!(!names.contains(&forbidden), "{forbidden}");
            assert!(!names.contains(&crate::tool_names::SUBAGENT_MANAGE_TASK));
            assert!(names.contains(&crate::tool_names::SUBAGENT_REPORT));
        }
        assert_eq!(
            sessions.operations.borrow().as_slice(),
            [Operation::UpdateTask(crate::subagent::tools::TaskUpdate {
                task_id: "task-1".into(),
                expected_revision: 1,
                state: crate::subagent::SubAgentTaskState::Done,
                summary: Some("/var/log uses 80%".into()),
                evidence_refs: vec![],
            })]
        );
        let stored = sessions.budget.sessions.inner.borrow();
        assert!(stored.as_ref().unwrap().conversation.iter().any(|message| {
            message.tool_call_id.as_deref() == Some("forbidden-call")
                && message.tool_ok != Some(true)
        }));
    }
}

#[tokio::test]
async fn a_device_wait_ends_the_turn_with_a_durable_wait() {
    let (sessions, child) = SubAgentSessions::prepared();
    let script = ScriptModel {
        turns: RefCell::new(
            [tool_use_args(
                "wait-call",
                crate::tool_names::SUBAGENT_WAIT_DEVICE,
                r#"{"target_ref":"device"}"#,
            )]
            .into(),
        ),
        requests: Rc::new(RefCell::new(Vec::new())),
    };
    let model = super::scheduled_continuation::ScheduledModel(&script);
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let registry = crate::subagent::tools::registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let heartbeat = HealthyLease;
    let runtime = runtime(&sessions, &model, &tools, &registry, &clock, &heartbeat);
    let outcome = run_preclaimed_subagent_turn(&runtime, child, &mut NullTurnSink)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::SubAgentsWaiting {
            wait_id: "wait-1".into()
        }
    );
    let stored = sessions.budget.sessions.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert!(stored.unclosed_tool_call_ids().is_empty());
    let mut resumed = stored.clone();
    let wait =
        crate::subagent::wait::resolve(&mut resumed, crate::subagent::wait::WaitStatus::Ready)
            .unwrap();
    assert_eq!(wait.wait_id, "wait-1");
    assert!(resumed.subagent_wait.is_none());
    let receipt = resumed
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("wait-call"))
        .unwrap();
    assert!(receipt.text.contains("\"ready\""));
}
