use super::*;
use std::cell::Cell;

/// A second claim is an error: the runtime already owns the occurrence/session.
struct PreclaimedStore<'a>(&'a MemSession);
#[async_trait(?Send)]
impl SessionSeam for PreclaimedStore<'_> {
    async fn agent_data_access(
        &self,
        session: &PersistedAgentSession,
        now: u64,
    ) -> Result<Option<crate::ai_agent::data_access::AgentDataToolAccess>, AgentError> {
        self.0.agent_data_access(session, now).await
    }

    async fn claim_turn(&self, _: ClaimTurnParams) -> Result<PersistedAgentSession, ClaimError> {
        panic!("scheduled execution must not claim the session again");
    }
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.0.save(session).await
    }
    async fn latest_input_revision(&self, id: &str) -> Result<Option<u64>, AgentError> {
        self.0.latest_input_revision(id).await
    }
    async fn settle_superseded(
        &self,
        session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        self.0.settle_superseded(session, now).await
    }
}
struct ScheduledHeartbeat {
    healthy: Cell<bool>,
    current: Cell<bool>,
    starts: RefCell<Vec<(String, u64)>>,
    drops: Rc<Cell<usize>>,
}
struct ScheduledGuard(Rc<Cell<usize>>);
impl crate::seam::HeartbeatGuard for ScheduledGuard {}
impl Drop for ScheduledGuard {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}
impl crate::seam::LeaseHeartbeat for ScheduledHeartbeat {
    fn start(&self, conversation_id: String, token: u64) -> Box<dyn crate::seam::HeartbeatGuard> {
        self.starts.borrow_mut().push((conversation_id, token));
        Box::new(ScheduledGuard(self.drops.clone()))
    }
    fn check_current(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + '_>> {
        Box::pin(async move { self.healthy.get() && self.current.get() })
    }
    fn is_healthy(&self) -> bool {
        self.healthy.get()
    }
}
pub(super) fn scheduled_policy() -> crate::model_egress::ModelEgressPolicy {
    crate::model_egress::ModelEgressPolicy {
        destination: desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
        selected_source_tools: Default::default(),
        export_authorization_id: "scheduled-export".into(),
        now_unix_ms: 1_000,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: true,
    }
}
pub(super) struct ScheduledModel<'a>(pub(super) &'a dyn ModelSeam);
#[async_trait(?Send)]
impl ModelSeam for ScheduledModel<'_> {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    fn model_egress_policy(
        &self,
    ) -> Result<Option<crate::model_egress::ModelEgressPolicy>, AgentError> {
        Ok(Some(scheduled_policy()))
    }
    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        self.0.context_policy(requirements).await
    }
    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.0.call(request, sink).await
    }
}
fn claimed() -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new(
        "conversation",
        "owner",
        "device",
        1,
        scope(),
        "2026-09-06T00:00:00Z",
    );
    session.surface = AgentSessionSurface::AiAgent;
    session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
    session.input_revision = 1;
    session.chain_id = "original-chain".into();
    session.automation_turns_used = 2;
    session.conversation.push(
        crate::model_message_labels::model_bound_user_message(
            "original".into(),
            "Report device status after the scheduled time.".into(),
            scheduled_policy().destination,
        )
        .unwrap(),
    );
    session
        .begin_turn(
            "scheduled-turn",
            Some("scheduled-run".into()),
            None,
            1,
            scope(),
            "2026-09-06T00:00:00Z",
        )
        .unwrap();
    session.adopt_trigger(
        crate::session::TriggerOrigin::ScheduledContinuation,
        "scheduled-turn",
    );
    session
}

#[tokio::test]
async fn preclaimed_turn_reaches_the_model_without_resetting_or_reclaiming_input() {
    exercise_preclaimed(false).await;
}

#[tokio::test]
async fn scheduled_permission_decision_uses_original_input_without_a_second_claim() {
    exercise_preclaimed(true).await;
}

async fn exercise_preclaimed(permission: bool) {
    let mem = MemSession::default();
    let store = PreclaimedStore(&mem);
    let model = ScriptModel {
        turns: RefCell::new([answer("scheduled answer")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let scheduled_model = ScheduledModel(&model);
    let mut deps = deps(&mem, &scheduled_model, &tools, &[], &clock);
    deps.session_seam = &store;
    deps.heartbeat = Some(&heartbeat);
    let mut session = claimed();
    if !permission {
        let original = &session.conversation[0];
        let mut input = ChatMessage::system_event(
            crate::native_ids::scheduled_message("scheduled-run"),
            "Send hello now.",
        );
        input.data_envelope = crate::model_message_labels::composed_envelope(
            &crate::model_content::ModelContent::server_text(&input.text),
            original.data_envelope.as_ref(),
            &input.message_id,
            crate::model_message_labels::ServerResultSource::ScheduledTaskInput,
            false,
        )
        .unwrap();
        session.conversation.push(input);
    }
    if permission {
        session.permission_requests.push(serde_json::from_value(serde_json::json!({
            "schema_version":crate::dynamic_run::PERMISSION_REQUEST_SCHEMA_VERSION, "request_id":"decision", "input_revision":1,
            "state":"denied", "created_at":"2026-09-06T00:00:00Z", "items":[{
                "item_id":"read", "provider_id":"desktop.session", "tool_name":"desktop_inspect_session",
                "expected_effect":"read_device", "resource_scope":["target:current_device"],
                "operation_scope":["observe"], "suggested_max_uses":1, "reason":"Inspect current device"
            }]
        })).unwrap());
    }
    let lease = session.lease_token;
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let outcome = if permission {
        assert!(
            resume_claimed_scheduled_permission_turn(
                &deps,
                session.clone(),
                "scheduled-run",
                "wrong-request",
                &mut sink
            )
            .await
            .is_err()
        );
        for state in [
            crate::dynamic_run::PermissionRequestState::Pending,
            crate::dynamic_run::PermissionRequestState::Replaced,
            crate::dynamic_run::PermissionRequestState::Withdrawn,
        ] {
            let mut invalid = session.clone();
            invalid.permission_requests[0].state = state;
            assert!(
                resume_claimed_scheduled_permission_turn(
                    &deps,
                    invalid,
                    "scheduled-run",
                    "decision",
                    &mut sink
                )
                .await
                .is_err()
            );
        }
        assert!(model.requests.borrow().is_empty());
        assert!(mem.inner.borrow().is_none());
        resume_claimed_scheduled_permission_turn(
            &deps,
            session,
            "scheduled-run",
            "decision",
            &mut sink,
        )
        .await
    } else {
        resume_claimed_scheduled_turn(&deps, session, "scheduled-run", &mut sink).await
    }
    .unwrap();
    assert!(matches!(outcome, LoopOutcome::Answered(_)));
    assert_eq!(model.requests.borrow().len(), 1);
    assert!(tools.calls.borrow().is_empty());
    let saved = mem.inner.borrow().as_ref().unwrap().clone();
    assert_eq!(saved.input_revision, 1);
    assert_eq!(saved.chain_id, "original-chain");
    assert_eq!(saved.automation_turns_used, 2);
    assert_eq!(saved.lease_token, lease);
    assert_eq!(saved.turn_state, TurnState::Idle);
    assert_eq!(
        saved
            .conversation
            .iter()
            .filter(|m| m.role == ChatRole::User
                && !crate::permission_resume::is_resume_control_message(m))
            .count(),
        1
    );
    assert_eq!(
        *heartbeat.starts.borrow(),
        vec![("conversation".into(), lease)]
    );
    assert_eq!(heartbeat.drops.get(), 1);
    let requests = model.requests.borrow();
    let bridges: Vec<_> = requests[0]
        .messages
        .iter()
        .filter(|message| crate::permission_resume::is_resume_control_message(message))
        .collect();
    assert_eq!(bridges.len(), 1);
    if !permission {
        assert!(bridges[0].text.contains("Send hello now."));
    }
    assert_eq!(
        crate::permission_resume::is_permission_resume_message(bridges[0]),
        permission
    );
    assert_eq!(
        saved.trigger_origin,
        crate::session::TriggerOrigin::ScheduledContinuation
    );
    assert_eq!(bridges[0].turn_id.as_deref(), Some("scheduled-turn"));
    assert!(bridges[0].message_id.contains("scheduled-turn"));
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| message.message_id.starts_with("runtime-latest-input-"))
    );
    assert_eq!(
        crate::permission_resume::latest_user_requirement(&saved.conversation)
            .unwrap()
            .message_id,
        "original"
    );
}

#[tokio::test]
async fn invalid_binding_or_missing_heartbeat_never_saves_or_calls_the_model() {
    for invalid in 0..3 {
        let mem = MemSession::default();
        let store = PreclaimedStore(&mem);
        let model = ScriptModel {
            turns: RefCell::new([answer("must not happen")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-09-06T00:00:01Z".to_string();
        let heartbeat = ScheduledHeartbeat {
            healthy: Cell::new(true),
            current: Cell::new(true),
            starts: RefCell::new(vec![]),
            drops: Rc::new(Cell::new(0)),
        };
        let scheduled_model = ScheduledModel(&model);
        let mut deps = deps(&mem, &scheduled_model, &tools, &[], &clock);
        deps.session_seam = &store;
        if invalid != 2 {
            deps.heartbeat = Some(&heartbeat);
        }
        let mut session = claimed();
        if invalid == 0 {
            session.trigger_origin = crate::session::TriggerOrigin::User;
        }
        let id = if invalid == 1 {
            "other-run"
        } else {
            "scheduled-run"
        };
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        assert!(
            resume_claimed_scheduled_turn(&deps, session, id, &mut sink)
                .await
                .is_err()
        );
        assert_eq!(*mem.saves.borrow(), 0);
        assert!(model.requests.borrow().is_empty());
        assert!(heartbeat.starts.borrow().is_empty());
    }
}

#[tokio::test]
async fn stale_save_new_input_and_unhealthy_lease_stop_before_model_execution() {
    for reason in 0..3 {
        let mem = MemSession {
            fail_save_at: (reason == 0).then_some(1),
            ..Default::default()
        };
        if reason == 1 {
            *mem.latest_revision.borrow_mut() = Some(2);
        }
        let store = PreclaimedStore(&mem);
        let model = ScriptModel {
            turns: RefCell::new([answer("must not happen")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-09-06T00:00:01Z".to_string();
        let heartbeat = ScheduledHeartbeat {
            healthy: Cell::new(reason != 2),
            current: Cell::new(true),
            starts: RefCell::new(vec![]),
            drops: Rc::new(Cell::new(0)),
        };
        let scheduled_model = ScheduledModel(&model);
        let mut deps = deps(&mem, &scheduled_model, &tools, &[], &clock);
        deps.session_seam = &store;
        deps.heartbeat = Some(&heartbeat);
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let result =
            resume_claimed_scheduled_turn(&deps, claimed(), "scheduled-run", &mut sink).await;
        if reason == 1 {
            assert!(matches!(result, Ok(LoopOutcome::Superseded { .. })));
        } else {
            assert!(result.is_err());
        }
        assert!(model.requests.borrow().is_empty());
        assert!(tools.calls.borrow().is_empty());
        assert_eq!(heartbeat.drops.get(), 1);
    }
}

struct ExpiringModel<'a> {
    inner: ScriptModel,
    heartbeat: &'a ScheduledHeartbeat,
}
#[async_trait(?Send)]
impl ModelSeam for ExpiringModel<'_> {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }
    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        let result = self.inner.call(request, sink).await;
        self.heartbeat.current.set(false);
        result
    }
}
#[tokio::test]
async fn lease_loss_during_model_response_cannot_dispatch_its_tool_proposal() {
    let mem = MemSession::default();
    let store = PreclaimedStore(&mem);
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let model = ExpiringModel {
        inner: ScriptModel {
            turns: RefCell::new([tool_use("late-call", "sysinfo")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        },
        heartbeat: &heartbeat,
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let scheduled_model = ScheduledModel(&model);
    let mut deps = deps(&mem, &scheduled_model, &tools, &registry, &clock);
    deps.session_seam = &store;
    deps.heartbeat = Some(&heartbeat);
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    assert!(
        resume_claimed_scheduled_turn(&deps, claimed(), "scheduled-run", &mut sink)
            .await
            .is_err()
    );
    assert!(
        heartbeat.healthy.get(),
        "background ticker has not noticed the change"
    );
    assert_eq!(model.inner.requests.borrow().len(), 1);
    assert!(tools.calls.borrow().is_empty());
    assert!(
        mem.inner
            .borrow()
            .as_ref()
            .unwrap()
            .conversation
            .iter()
            .all(|message| message.tool_calls.is_empty())
    );
    assert_eq!(heartbeat.drops.get(), 1);
}

struct ExpiringTools<'a> {
    calls: Cell<usize>,
    heartbeat: &'a ScheduledHeartbeat,
}
#[async_trait(?Send)]
impl ToolSeam for ExpiringTools<'_> {
    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.calls.set(self.calls.get() + 1);
        self.heartbeat.current.set(false);
        Ok(ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "first result".into(),
            image_data_url: None,
            document_preview: None,
        })
    }
}
#[tokio::test]
async fn lease_loss_between_tools_closes_unexecuted_calls_without_dispatching_them() {
    let mem = MemSession::default();
    let store = PreclaimedStore(&mem);
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let mut turn = tool_use("first", "sysinfo");
    turn.tool_calls.push(ToolCall {
        id: "second".into(),
        name: "sysinfo".into(),
        arguments_json: "{}".into(),
    });
    let model = ScriptModel {
        turns: RefCell::new([turn].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = ExpiringTools {
        calls: Cell::new(0),
        heartbeat: &heartbeat,
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let scheduled_model = ScheduledModel(&model);
    let mut deps = deps(&mem, &scheduled_model, &tools, &registry, &clock);
    deps.session_seam = &store;
    deps.heartbeat = Some(&heartbeat);
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    assert!(
        resume_claimed_scheduled_turn(&deps, claimed(), "scheduled-run", &mut sink)
            .await
            .is_err()
    );
    assert_eq!(tools.calls.get(), 1);
    let saved = mem.inner.borrow().as_ref().unwrap().clone();
    assert_eq!(
        saved
            .conversation
            .iter()
            .filter(|message| message.role == ChatRole::Tool)
            .count(),
        2
    );
    assert!(saved.conversation.iter().any(|message| {
        message
            .text
            .contains("tool was not run because the turn lease")
    }));
    assert_eq!(heartbeat.drops.get(), 1);
}

#[tokio::test]
async fn scheduled_original_must_remain_exportable_before_any_save_or_model_call() {
    for reason in [0, 1, 3, 4] {
        let mem = MemSession::default();
        let model = ScriptModel {
            turns: RefCell::new([answer("must not happen")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-09-06T00:00:01Z".to_string();
        let heartbeat = ScheduledHeartbeat {
            healthy: Cell::new(true),
            current: Cell::new(true),
            starts: RefCell::new(vec![]),
            drops: Rc::new(Cell::new(0)),
        };
        let scheduled_model = ScheduledModel(&model);
        let model_seam: &dyn ModelSeam = if reason == 0 {
            &model
        } else {
            &scheduled_model
        };
        let mut deps = deps(&mem, model_seam, &tools, &[], &clock);
        deps.heartbeat = Some(&heartbeat);
        let mut session = claimed();
        match reason {
            0 => {}
            1 => session.conversation[0].data_envelope = None,
            3 => session.conversation[0].text.push_str("tampered"),
            _ => session.conversation[0]
                .data_envelope
                .as_mut()
                .unwrap()
                .allowed_destinations
                .clear(),
        }
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        assert!(
            resume_claimed_scheduled_turn(&deps, session, "scheduled-run", &mut sink)
                .await
                .is_err()
        );
        assert_eq!(*mem.saves.borrow(), 0);
        assert!(model.requests.borrow().is_empty());
        assert!(tools.calls.borrow().is_empty());
        assert!(heartbeat.starts.borrow().is_empty());
    }
}

#[tokio::test]
async fn fresh_task_turn_rejects_extra_state_and_drives_without_reclaiming() {
    use crate::schedule::{
        definition::ScheduledTaskDefinition,
        fresh_session::{FreshSessionInput, initial_session},
    };
    use crate::session::TriggerOrigin;
    let prompt = "Produce the scheduled report";
    let contract = ScheduledTaskDefinition {
        schedule_id: "task".into(),
        approved_by_ai: false,
        task_revision: 1,
        target_device_id: "device".into(),
        prompt: prompt.into(),
        locale: None,
        model_id: None,
        policy_revision: 0,
        budget: desk_agent_protocol::schedule::policy::TaskBudget {
            max_runs_per_utc_day: 1,
            max_calls_per_run: 1,
            max_model_tokens_per_run: 1000,
            max_runtime_seconds: 60,
        },
    };
    let mut session = initial_session(
        &contract,
        FreshSessionInput {
            run_id: "schedule-run-first",
            actor_id: "1",
            prompt,
            locale: None,
            policy_revision: 1,
            scope: scope(),
            now: "2026-09-06T00:00:00Z",
        },
    )
    .unwrap();
    session.version = 1;
    let mem = MemSession::default();
    let store = PreclaimedStore(&mem);
    let model = ScriptModel {
        turns: RefCell::new([answer("report")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let model_seam = ScheduledModel(&model);
    let published = crate::subagent::creation::ScheduledCreationSource::capture(
        desk_agent_protocol::capability_grant::TaskGrantProvenance {
            schedule_id: "task".into(),
            scheduled_run_id: session.conversation_id.clone(),
            task_revision: 1,
            policy_revision: 0,
            recovery_epoch: 1,
        },
        &contract,
        desk_utils::datetime::parse_rfc3339(&session.created_at)
            .map(desk_utils::datetime::unix_millis)
            .unwrap(),
    )
    .unwrap();
    let creation = crate::subagent::creation::CreationEnvelope::capture_scheduled(
        &session,
        published,
        scheduled_policy().destination,
    )
    .unwrap();
    session.delegation_group_id = Some(creation.group_id().unwrap());
    session.conversation[0] = creation.owner_requirement.clone();
    session.version = 2;
    let mut deps = deps(&mem, &model_seam, &tools, &[], &clock);
    deps.session_seam = &store;
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    assert!(
        resume_claimed_fresh_task_turn(
            &deps,
            session.clone(),
            &contract,
            &creation,
            "schedule-run-first",
            None,
            &mut sink
        )
        .await
        .is_err()
    );
    deps.heartbeat = Some(&heartbeat);
    for change in [
        "message", "origin", "handled", "chain", "run", "unbound", "group", "label",
    ] {
        let mut changed = session.clone();
        let mut run = "schedule-run-first";
        match change {
            "message" => changed.conversation.push(ChatMessage::text(
                "old",
                ChatRole::Assistant,
                "old answer",
            )),
            "origin" => changed.trigger_origin = TriggerOrigin::User,
            "handled" => changed.handled_input_seq = 1,
            "chain" => changed.automation_turns_used = 1,
            "run" => run = "schedule-run-other",
            "unbound" => changed.version = 1,
            "group" => changed.delegation_group_id = Some("dg-other".into()),
            "label" => changed.conversation[0].data_envelope = None,
            _ => unreachable!(),
        }
        assert!(
            resume_claimed_fresh_task_turn(
                &deps, changed, &contract, &creation, run, None, &mut sink
            )
            .await
            .is_err(),
            "{change}"
        );
    }
    assert!(model.requests.borrow().is_empty());
    assert!(mem.inner.borrow().is_none());
    let lease = session.lease_token;
    let result = resume_claimed_fresh_task_turn(
        &deps,
        session,
        &contract,
        &creation,
        "schedule-run-first",
        None,
        &mut sink,
    )
    .await
    .unwrap();
    assert!(matches!(result, LoopOutcome::Answered(_)));
    assert_eq!(model.requests.borrow().len(), 1);
    let saved = mem.inner.borrow().as_ref().unwrap().clone();
    assert_eq!(saved.trigger_origin, TriggerOrigin::ScheduledTask);
    assert_eq!(saved.lease_token, lease);
    assert_eq!(saved.input_revision, 1);
    let input = saved.conversation.first().unwrap();
    assert_eq!(
        input
            .data_envelope
            .as_ref()
            .unwrap()
            .provenance
            .source_provider_id,
        crate::schedule::published_input::PUBLISHED_INPUT_PROVIDER
    );
    let destination = input.data_envelope.as_ref().unwrap().allowed_destinations[0].clone();
    crate::schedule::published_input::validate_published_input(
        input,
        "schedule-run-first",
        &contract,
        &destination,
    )
    .unwrap();
    assert_eq!(
        saved
            .conversation
            .iter()
            .filter(|message| message.role == ChatRole::User)
            .count(),
        1
    );
    assert!(tools.calls.borrow().is_empty());
}

/// A scheduled turn that runs out of steps without an answer fails with that
/// reason, so its run settles instead of waiting for an answer.
#[tokio::test]
async fn a_scheduled_turn_that_runs_out_of_steps_fails_with_its_reason() {
    let mem = MemSession::default();
    let store = PreclaimedStore(&mem);
    let names = ["sysinfo", "logs"];
    let model = ScriptModel {
        turns: RefCell::new(
            (0..6)
                .map(|step| tool_use(&format!("call-{step}"), names[step % names.len()]))
                .collect(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "observed".into(),
    };
    let registry = vec![
        read_tool("sysinfo", Capability::SystemReadInfo),
        read_tool("logs", Capability::SystemReadContainerLogs),
    ];
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let scheduled_model = ScheduledModel(&model);
    let mut deps = deps(&mem, &scheduled_model, &tools, &registry, &clock);
    deps.session_seam = &store;
    deps.heartbeat = Some(&heartbeat);
    deps.max_steps_per_turn = 2;
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let outcome = resume_claimed_scheduled_turn(&deps, claimed(), "scheduled-run", &mut sink)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget)
    );
    let saved = mem.inner.borrow().as_ref().unwrap().clone();
    assert_eq!(saved.turn_state, TurnState::Failed);
    let error = saved.terminal_error.unwrap();
    assert_eq!(
        error.error_code,
        Some(desk_utils::error::DeskErrorCode::AI_AGENT_STEP_LIMIT_EXCEEDED.code())
    );
    assert_eq!(Some(error), crate::stream::terminal_error_for(&outcome));
}

/// The scheduled run's context is rebuilt at the tail of every model request
/// of the bound turn and never saved; a run that becomes the last one
/// between two steps says so at the next step.
struct RunContextStore<'a> {
    inner: PreclaimedStore<'a>,
    contexts:
        RefCell<std::collections::VecDeque<crate::schedule::run_context::ScheduledRunContext>>,
}
#[async_trait(?Send)]
impl SessionSeam for RunContextStore<'_> {
    async fn agent_data_access(
        &self,
        session: &PersistedAgentSession,
        now: u64,
    ) -> Result<Option<crate::ai_agent::data_access::AgentDataToolAccess>, AgentError> {
        self.inner.agent_data_access(session, now).await
    }
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError> {
        self.inner.claim_turn(params).await
    }
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError> {
        self.inner.save(session).await
    }
    async fn latest_input_revision(&self, id: &str) -> Result<Option<u64>, AgentError> {
        self.inner.latest_input_revision(id).await
    }
    async fn settle_superseded(
        &self,
        session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        self.inner.settle_superseded(session, now).await
    }
    async fn load_scheduled_run(
        &self,
        session: &PersistedAgentSession,
    ) -> Result<crate::schedule::run_context::ScheduledRunContext, AgentError> {
        assert_eq!(
            session.scheduled_request.as_ref().unwrap().run_id,
            "scheduled-run"
        );
        Ok(self.contexts.borrow_mut().pop_front().unwrap())
    }
}

#[tokio::test]
async fn every_request_of_a_bound_turn_ends_with_the_current_run_context() {
    use crate::schedule::run_context::ScheduledRunContext;
    let mem = MemSession::default();
    let context = |is_last| ScheduledRunContext {
        schedule_id: "schedule".into(),
        run_id: "scheduled-run".into(),
        run_number: 3,
        max_runs: Some(5),
        end_at: Some("2026-09-06T00:05:00Z".into()),
        is_last,
    };
    let store = RunContextStore {
        inner: PreclaimedStore(&mem),
        contexts: RefCell::new([context(false), context(true)].into()),
    };
    let model = ScriptModel {
        turns: RefCell::new([tool_use("call-0", "sysinfo"), answer("sampled")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "observed".into(),
    };
    let registry = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
    let clock = || "2026-09-06T00:00:01Z".to_string();
    let heartbeat = ScheduledHeartbeat {
        healthy: Cell::new(true),
        current: Cell::new(true),
        starts: RefCell::new(vec![]),
        drops: Rc::new(Cell::new(0)),
    };
    let scheduled_model = ScheduledModel(&model);
    let mut deps = deps(&mem, &scheduled_model, &tools, &registry, &clock);
    deps.session_seam = &store;
    deps.heartbeat = Some(&heartbeat);
    let mut session = claimed();
    session.scheduled_request = Some(Box::new(
        crate::ai_agent::scheduled_retrieval::ScheduledRequestBinding {
            schedule_id: "schedule".into(),
            run_id: "scheduled-run".into(),
            execution_target: crate::dynamic_run::AgentInputTarget::fixed("device".into()),
            original_read_context: None,
            recorded_at_unix_ms: 1,
        },
    ));
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let outcome = resume_claimed_scheduled_turn(&deps, session, "scheduled-run", &mut sink)
        .await
        .unwrap();
    assert!(matches!(outcome, LoopOutcome::Answered(_)), "{outcome:?}");
    let requests = model.requests.borrow();
    assert_eq!(requests.len(), 2);
    for (request, last) in requests.iter().zip([false, true]) {
        let notice = request.messages.last().unwrap();
        assert!(notice.message_id.starts_with("scheduled-run-context-"));
        let body: serde_json::Value = serde_json::from_str(&notice.text).unwrap();
        assert_eq!(body["run_number"], 3);
        assert_eq!(body["max_runs"], 5);
        assert_eq!(body["last_run"], last);
        assert_eq!(notice.text.contains("stop background services"), last);
    }
    assert!(store.contexts.borrow().is_empty());
    let saved = mem.inner.borrow().as_ref().unwrap().clone();
    assert!(
        !saved
            .conversation
            .iter()
            .any(|message| message.message_id.starts_with("scheduled-run-context-"))
    );
}
