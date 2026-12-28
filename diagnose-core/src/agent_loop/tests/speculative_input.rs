//! Tests for speculative current-input safety review in the shared loop.

use super::*;
use crate::chat::{MessageSafetyReviewStatus, SafetyRetractionKind};
use crate::content_safety::{SpeculativeInputOutcome, content_blocked_error};
use crate::seam::{DelegationCallSettlement, SpeculativeCurrentInputPermit};
use desk_agent_protocol::content_safety::{ContentSafetyDecision, StreamRetractionReason};
use desk_utils::error::DeskErrorCode;
use std::cell::Cell;
use std::collections::VecDeque;

fn speculative_deps<'a>(
    sess: &'a SpeculativeSession,
    model: &'a dyn ModelSeam,
    tools: &'a dyn ToolSeam,
    registry: &'a [RegisteredTool],
    clock: &'a dyn Fn() -> String,
) -> LoopDeps<'a> {
    LoopDeps {
        response_locale: None,
        interactive_user_home: None,
        interactive_user_home_incarnation: None,
        session_seam: sess,
        model,
        tools,
        content_safety: crate::content_safety::ContentSafetyMode::Disabled,
        registry,
        provider_registry: None,
        capability_inventory: None,
        capability_permission_candidates: &[],
        capability_catalog_metrics: None,
        response_format: ResponseFormatSpec::None,
        system_prompt: crate::agentic_prompt::build_agentic_system_message(None),
        max_steps_per_turn: crate::MAX_STEPS_PER_TURN,
        max_same_tool_per_turn: crate::MAX_SAME_TOOL_PER_TURN,
        clock,
        heartbeat: None,
        known_secrets: Default::default(),
    }
}

fn pending_user_message(id: &str, text: &str) -> ChatMessage {
    let mut message = ChatMessage::text(id, ChatRole::User, text);
    message.safety_review_status = Some(MessageSafetyReviewStatus::Pending);
    message
}

fn plain_session(conversation: Vec<ChatMessage>) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-12-28T00:00:00Z",
    );
    session.conversation = conversation;
    session.input_revision = 1;
    session.latest_input_seq = 2;
    session.handled_input_seq = 1;
    session
}

struct SpeculativeSession {
    budget: delegation_budget::BudgetSessions,
    reconcile_calls: RefCell<Vec<SpeculativeCurrentInputPermit>>,
    reconcile_mode: RefCell<ReconcileMode>,
    advance_latest_seq_before_terminal: Cell<Option<u64>>,
    initial_session: RefCell<Option<PersistedAgentSession>>,
}

#[derive(Clone, Copy)]
enum ReconcileMode {
    LeavePending,
    ReturnErr,
}

impl SpeculativeSession {
    fn new(session: PersistedAgentSession) -> Self {
        Self {
            budget: delegation_budget::BudgetSessions::default(),
            reconcile_calls: RefCell::new(Vec::new()),
            reconcile_mode: RefCell::new(ReconcileMode::LeavePending),
            advance_latest_seq_before_terminal: Cell::new(None),
            initial_session: RefCell::new(Some(session)),
        }
    }

    fn stored(&self) -> PersistedAgentSession {
        self.budget.sessions.inner.borrow().clone().unwrap()
    }
}

#[async_trait(?Send)]
impl SessionSeam for SpeculativeSession {
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        if let Some(existing) = self.initial_session.borrow_mut().take() {
            *self.budget.sessions.inner.borrow_mut() = Some(existing);
        }
        self.budget.claim_turn(params).await
    }

    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.budget.save(session).await
    }

    async fn reserve_delegation_call(
        &self,
        session: &PersistedAgentSession,
        logical_id: &str,
        kind: crate::subagent::reservation::DelegationCallKind,
        digest: &str,
        upper: crate::goal::GoalUsage,
        now: &str,
    ) -> Result<crate::subagent::reservation::CallAdmission, AgentError> {
        self.budget
            .reserve_delegation_call(session, logical_id, kind, digest, upper, now)
            .await
    }

    async fn settle_delegation_call(
        &self,
        reservation: &crate::subagent::reservation::DelegationCallReservation,
        settlement: DelegationCallSettlement,
        now: &str,
    ) -> Result<(), AgentError> {
        self.budget
            .settle_delegation_call(reservation, settlement, now)
            .await
    }

    async fn reconcile_pending_input_before_terminal(
        &self,
        session: &mut PersistedAgentSession,
        permit: &SpeculativeCurrentInputPermit,
    ) -> Result<(), AgentError> {
        self.reconcile_calls.borrow_mut().push(permit.clone());
        if let Some(new_seq) = self.advance_latest_seq_before_terminal.get() {
            session.latest_input_seq = new_seq;
        }
        match *self.reconcile_mode.borrow() {
            ReconcileMode::LeavePending => Ok(()),
            ReconcileMode::ReturnErr => Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "synthetic reconcile failure".into(),
                retryable: true,
                safe_for_model: false,
                error_code: None,
            }),
        }
    }
}

struct SpeculativeModel {
    turns: RefCell<VecDeque<Result<ModelTurn, AgentError>>>,
    requests: Rc<RefCell<Vec<ModelRequest>>>,
    outcome_on_call: RefCell<Option<SpeculativeInputOutcome>>,
    ensure_outcomes: RefCell<VecDeque<Result<SpeculativeInputOutcome, AgentError>>>,
    ensure_calls: RefCell<Vec<SpeculativeCurrentInputPermit>>,
    source: Option<SourceContextKey>,
    max_context_tokens: usize,
}

impl SpeculativeModel {
    fn new(turn: Result<ModelTurn, AgentError>, outcome: Option<SpeculativeInputOutcome>) -> Self {
        Self {
            turns: RefCell::new([turn].into()),
            requests: Rc::new(RefCell::new(Vec::new())),
            outcome_on_call: RefCell::new(outcome),
            ensure_outcomes: RefCell::new(VecDeque::new()),
            ensure_calls: RefCell::new(Vec::new()),
            source: Some(SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "test",
                "test",
                "test",
            )),
            max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
        }
    }
}

#[async_trait(?Send)]
impl ModelSeam for SpeculativeModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        _requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        let Some(source) = &self.source else {
            return Err(AgentError {
                kind: AgentErrorKind::Internal,
                message: "context policy disabled".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            });
        };
        crate::model_context::PinnedContextPolicy::checkpoint_summary(
            source.clone(),
            1,
            self.max_context_tokens,
            1,
        )
        .map_err(model_context_error)
    }

    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        let source = self.source.as_ref().expect("source configured");
        Ok(crate::model_context::CompressorProvenanceV1 {
            source_context_key: source.as_str().to_string(),
            connection_revision: 1,
            model_profile_revision: 1,
            prompt_version: crate::model_context::CONTEXT_SUMMARY_PROMPT_VERSION.into(),
            schema_version: crate::model_context::CONTEXT_SUMMARY_SCHEMA_VERSION,
            provider_call_key: "d".repeat(64),
            created_at: created_at.into(),
            created_turn_id: turn_id.into(),
        })
    }

    async fn ensure_pending_input_reviewed(
        &self,
        permit: &SpeculativeCurrentInputPermit,
    ) -> Result<SpeculativeInputOutcome, AgentError> {
        self.ensure_calls.borrow_mut().push(permit.clone());
        Ok(self
            .ensure_outcomes
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(SpeculativeInputOutcome::Allowed))?)
    }

    fn take_speculative_input_outcome(&self) -> Option<SpeculativeInputOutcome> {
        self.outcome_on_call.borrow_mut().take()
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.requests.borrow_mut().push(request);
        let turn = self
            .turns
            .borrow_mut()
            .pop_front()
            .expect("scripted turn")?;
        if !turn.text.is_empty() {
            sink.on_text_delta(&turn.text);
        }
        Ok(turn)
    }
}

fn unavailable_error() -> AgentError {
    AgentError {
        kind: AgentErrorKind::ContentSafetyUnavailable,
        message: "Content safety review is temporarily unavailable.".into(),
        retryable: true,
        safe_for_model: false,
        error_code: Some(DeskErrorCode::AI_CONTENT_SAFETY_UNAVAILABLE.code()),
    }
}

#[test]
fn active_pending_input_permit_requires_single_latest_user_message() {
    let mut session = plain_session(vec![
        ChatMessage::text("u1", ChatRole::User, "first"),
        pending_user_message("u2", "second"),
    ]);
    session.lease_token = 42;
    let permit = phases::active_pending_input_permit(&session).expect("permit");
    assert_eq!(
        permit,
        SpeculativeCurrentInputPermit {
            message_id: "u2".into(),
            input_revision: 1,
            lease_token: "42".into(),
        }
    );

    // An earlier pending message disqualifies the permit.
    session.conversation[0].safety_review_status = Some(MessageSafetyReviewStatus::Pending);
    assert!(phases::active_pending_input_permit(&session).is_none());

    // A non-latest user message being pending also disqualifies the permit.
    session.conversation[1].safety_review_status = None;
    assert!(phases::active_pending_input_permit(&session).is_none());
}

#[tokio::test]
async fn repeat_as_skips_pending_user_input_and_injects_permit() {
    let initial = plain_session(vec![
        ChatMessage::text("u1", ChatRole::User, "earlier requirement"),
        pending_user_message("u2", "latest unreviewed input"),
    ]);
    let sess = SpeculativeSession::new(initial);
    let model = SpeculativeModel::new(Ok(answer("ok")), Some(SpeculativeInputOutcome::Allowed));
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-12-28T00:00:01Z".to_string();
    let mut sink = NullTurnSink;
    let outcome = run_agent_turn(
        &speculative_deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        pending_user_message("u2", "latest unreviewed input"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("ok".into()));
    let requests = model.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|msg| !msg.message_id.starts_with("runtime-latest-input-"))
    );
    let permit = requests[0]
        .speculative_input_permit
        .as_ref()
        .expect("permit injected");
    assert_eq!(permit.message_id, "u2");
    assert_eq!(permit.input_revision, 1);

    let stored = sess.stored();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert_eq!(
        stored
            .conversation
            .iter()
            .find(|msg| msg.message_id == "u2")
            .unwrap()
            .safety_review_status,
        None
    );
}

#[tokio::test]
async fn model_phase_rejected_and_unavailable_abort_with_speculative_settlement() {
    for (outcome, expected_kind, expected_loop, expected_event) in [
        (
            SpeculativeInputOutcome::Rejected {
                decision: ContentSafetyDecision::Block,
            },
            SafetyRetractionKind::PolicyBlocked,
            LoopOutcome::ContentRejected(ContentSafetyDecision::Block),
            format!(
                "retracted:{:?}:{:?}",
                StreamRetractionReason::PolicyBlocked,
                Some(content_blocked_error().error_code.unwrap())
            ),
        ),
        (
            SpeculativeInputOutcome::Unavailable(unavailable_error()),
            SafetyRetractionKind::SafetyUnavailable,
            LoopOutcome::ContentSafetyUnavailable(unavailable_error()),
            format!(
                "retracted:{:?}:{:?}",
                StreamRetractionReason::SafetyUnavailable,
                Some(DeskErrorCode::AI_CONTENT_SAFETY_UNAVAILABLE.code())
            ),
        ),
    ] {
        let initial = plain_session(vec![pending_user_message("u", "sensitive unreviewed")]);
        let sess = SpeculativeSession::new(initial);
        let model = SpeculativeModel::new(Ok(answer("never commit")), Some(outcome));
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(Vec::new())),
            reply: "unused".into(),
        };
        let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "2026-12-28T00:00:01Z".to_string();
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut sink = SafetyEventLog(events.clone());
        let actual = run_agent_turn(
            &speculative_deps(&sess, &model, &tools, &reg, &clock),
            claim(),
            pending_user_message("u", "sensitive unreviewed"),
            &mut sink,
        )
        .await
        .unwrap();

        assert_eq!(actual, expected_loop);
        let settlements = sess.budget.settlements.borrow();
        assert_eq!(settlements.len(), 1);
        assert_eq!(
            settlements[0].1,
            DelegationCallSettlement::SpeculativeAborted
        );
        assert!(events.borrow().iter().any(|item| item == &expected_event));

        let stored = sess.stored();
        assert_eq!(stored.turn_state, TurnState::Idle);
        assert_eq!(stored.handled_input_seq, 2);
        let user_msg = stored
            .conversation
            .iter()
            .find(|msg| msg.message_id == "u")
            .unwrap();
        assert_eq!(
            user_msg.safety_review_status,
            Some(MessageSafetyReviewStatus::Retracted(expected_kind))
        );
        assert!(!user_msg.text.contains("sensitive unreviewed"));
        assert!(stored.conversation.iter().all(|m| m.text != "never commit"));
    }
}

#[tokio::test]
async fn compression_rejects_pending_input_before_reserving_budget_or_calling_model() {
    let initial = plain_session(vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(48000)),
        pending_user_message("u-cur", "blocked before compression"),
    ]);
    let sess = SpeculativeSession::new(initial);
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let mut model = SpeculativeModel::new(Ok(answer("unreachable")), None);
    model.source = Some(source);
    model
        .ensure_outcomes
        .borrow_mut()
        .push_back(Ok(SpeculativeInputOutcome::Rejected {
            decision: ContentSafetyDecision::Block,
        }));
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-12-28T00:00:01Z".to_string();
    let mut loop_deps = speculative_deps(&sess, &model, &tools, &reg, &clock);
    loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut sink = SafetyEventLog(events.clone());

    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        pending_user_message("u-cur", "blocked before compression"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(
        outcome,
        LoopOutcome::ContentRejected(ContentSafetyDecision::Block)
    );
    assert_eq!(model.ensure_calls.borrow().len(), 1);
    assert_eq!(model.ensure_calls.borrow()[0].message_id, "u-cur");
    assert!(model.requests.borrow().is_empty());
    assert!(sess.budget.reservations.borrow().is_empty());
    assert!(events.borrow().iter().any(|item| {
        item == &format!(
            "retracted:{:?}:{:?}",
            StreamRetractionReason::PolicyBlocked,
            Some(DeskErrorCode::AI_CONTENT_BLOCKED.code())
        )
    }));

    let stored = sess.stored();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert_eq!(stored.handled_input_seq, 2);
    let user_msg = stored
        .conversation
        .iter()
        .find(|msg| msg.message_id == "u-cur")
        .unwrap();
    assert_eq!(
        user_msg.safety_review_status,
        Some(MessageSafetyReviewStatus::Retracted(
            SafetyRetractionKind::PolicyBlocked
        ))
    );
}

#[tokio::test]
async fn terminal_exit_reconciles_retracts_pending_input_to_idle_without_skipping_newer_seq() {
    let initial = plain_session(vec![pending_user_message("u-err", "unreviewed on error")]);
    let sess = SpeculativeSession::new(initial);
    *sess.reconcile_mode.borrow_mut() = ReconcileMode::ReturnErr;
    sess.advance_latest_seq_before_terminal.set(Some(5));

    let model = SpeculativeModel::new(
        Err(AgentError {
            kind: AgentErrorKind::ModelUnavailable,
            message: "synthetic transport failure".into(),
            retryable: true,
            safe_for_model: false,
            error_code: None,
        }),
        None,
    );
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-12-28T00:00:01Z".to_string();
    let mut sink = NullTurnSink;

    let result = run_agent_turn(
        &speculative_deps(&sess, &model, &tools, &reg, &clock),
        claim(),
        pending_user_message("u-err", "unreviewed on error"),
        &mut sink,
    )
    .await;

    assert!(result.is_err());
    assert_eq!(model.requests.borrow().len(), 1);
    assert_eq!(sess.reconcile_calls.borrow().len(), 1);
    assert_eq!(sess.reconcile_calls.borrow()[0].message_id, "u-err");

    let stored = sess.stored();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert_eq!(stored.latest_input_seq, 5);
    assert_eq!(stored.handled_input_seq, 2);
    let user_msg = stored
        .conversation
        .iter()
        .find(|msg| msg.message_id == "u-err")
        .unwrap();
    assert_eq!(
        user_msg.safety_review_status,
        Some(MessageSafetyReviewStatus::Retracted(
            SafetyRetractionKind::SafetyUnavailable
        ))
    );
    assert!(!user_msg.text.contains("unreviewed on error"));
}

#[tokio::test]
async fn compression_allows_pending_input_clears_status_and_proceeds() {
    let initial = plain_session(vec![
        ChatMessage::text("old-a", ChatRole::User, "a".repeat(8000)),
        ChatMessage::text("old-b", ChatRole::Assistant, "b".repeat(48000)),
        pending_user_message("u-ok", "allowed before compression"),
    ]);
    let sess = SpeculativeSession::new(initial);
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let summary = serde_json::json!({
        "goals": [{"text": "preserve the earlier goal", "source_message_ids": ["old-a"]}],
        "historical_constraints": [], "reported_observations": [],
        "completed_actions": [], "unresolved_questions": [], "next_steps": [],
        "important_identifiers": [], "omitted_evidence": []
    })
    .to_string();
    let compression_turn = ModelTurn {
        text: summary,
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        },
        provider_meta: ProviderResponseMeta::without_reasoning(StopReason::EndTurn),
        ..Default::default()
    };
    let mut model = SpeculativeModel::new(Ok(compression_turn), None);
    model.source = Some(source);
    model
        .turns
        .borrow_mut()
        .push_back(Ok(answer("after-compress")));
    model
        .ensure_outcomes
        .borrow_mut()
        .push_back(Ok(SpeculativeInputOutcome::Allowed));
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(Vec::new())),
        reply: "unused".into(),
    };
    let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-12-28T00:00:01Z".to_string();
    let mut loop_deps = speculative_deps(&sess, &model, &tools, &reg, &clock);
    loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(40000));
    let mut sink = NullTurnSink;

    let outcome = run_agent_turn(
        &loop_deps,
        claim(),
        pending_user_message("u-ok", "allowed before compression"),
        &mut sink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("after-compress".into()));
    assert_eq!(model.ensure_calls.borrow().len(), 1);
    assert_eq!(model.ensure_calls.borrow()[0].message_id, "u-ok");
    assert_eq!(model.requests.borrow().len(), 2);
    assert!(
        model.requests.borrow()[1]
            .speculative_input_permit
            .is_none()
    );

    let stored = sess.stored();
    assert_eq!(stored.turn_state, TurnState::Idle);
    assert_eq!(
        stored
            .conversation
            .iter()
            .find(|msg| msg.message_id == "u-ok")
            .unwrap()
            .safety_review_status,
        None
    );
}
