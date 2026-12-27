use super::*;
use crate::goal::{GoalLimits, GoalModelBinding, GoalOpening, GoalRun, GoalSegmentEnd};

fn fixture(background: bool) -> (MemSession, PersistedAgentSession) {
    let now = "2026-06-20T00:00:00Z";
    let at = desk_utils::datetime::parse_rfc3339(now)
        .map(desk_utils::datetime::unix_millis)
        .unwrap() as u64;
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), now);
    session.surface = AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.begin_focus_epoch(1, Vec::<String>::new()).unwrap();
    let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "gateway".into(),
        connection_revision: 1,
        model_id: "model".into(),
        profile_revision: 1,
    };
    session.conversation.push(
        crate::model_message_labels::model_bound_user_message(
            "user".into(),
            "Finish the verified report".into(),
            destination,
        )
        .unwrap(),
    );
    let mut goal = GoalRun::new(
        "goal".into(),
        "conv".into(),
        "actor".into(),
        crate::dynamic_run::AgentInputTarget::fixed("device".into()),
        "device".into(),
        "Finish the verified report".into(),
        "user".into(),
        GoalOpening::OwnerRequest,
        GoalModelBinding {
            connection_id: "gateway".into(),
            connection_revision: 1,
            profile_revision: 1,
            model_id: "model".into(),
        },
        1,
        at - 1000,
        GoalLimits {
            model_tokens: 10_000_000,
            ..GoalLimits::default()
        },
    )
    .unwrap();
    goal.claim_slice(at).unwrap();
    session.begin_goal_segment("goal", "user", 1, 1, 1).unwrap();
    session
        .begin_turn("turn-1", Some("req".into()), None, 1, scope(), now)
        .unwrap();
    session.adopt_trigger(TriggerOrigin::GoalContinuation, "turn-1");
    if background {
        session.execution_state = ExecutionState::Executing {
            action: crate::session::ActionIdentity::agent_exec(1, "task", "generation"),
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        };
    }
    let store = MemSession {
        goal: RefCell::new(Some(goal)),
        inner: RefCell::new(Some(session.clone())),
        ..Default::default()
    };
    (store, session)
}

fn seed_goal_page(session: &mut PersistedAgentSession, store: &mut MemSession) {
    super::context_boundaries::append_consumed_page(
        session,
        store,
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
    );
    *store.inner.borrow_mut() = Some(session.clone());
}

fn page_is_released(store: &MemSession) -> bool {
    store
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .conversation
        .iter()
        .find(|m| m.message_id == "read-result")
        .unwrap()
        .attachment_read
        .as_ref()
        .unwrap()
        .released
}

async fn run_script(
    turns: Vec<ModelTurn>,
    background: bool,
) -> (LoopOutcome, MemSession, Vec<ModelRequest>) {
    let (mut store, mut session) = fixture(background);
    seed_goal_page(&mut session, &mut store);
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new(turns.into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "observed".into(),
    };
    let registry = crate::goal_tools::registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let result = run_preclaimed_goal_slice(
        &deps(&store, &model, &tools, &registry, &clock),
        session,
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let captured = requests.borrow().clone();
    (result, store, captured)
}

#[tokio::test]
async fn goal_control_settles_with_a_protected_sibling_or_an_unrewritable_page() {
    for protect_sibling in [true, false] {
        let (mut store, mut session) = fixture(false);
        seed_goal_page(&mut session, &mut store);
        let call = session
            .conversation
            .iter()
            .position(|m| m.message_id == "read-call")
            .unwrap();
        if protect_sibling {
            let mut sibling = session.conversation[call].tool_calls[0].clone();
            sibling.id = "peer".into();
            session.conversation[call].tool_calls.push(sibling);
            session
                .conversation
                .push(ChatMessage::tool_result("ready-peer", "peer", "OK"));
            let mut goal = store.goal.borrow_mut();
            let goal = goal.as_mut().unwrap();
            let mut wait = crate::goal_continuation::GoalWorkWait::new(
                goal,
                &session,
                "wait",
                vec![crate::session::ActionIdentity::agent_exec(
                    1,
                    "task",
                    "generation",
                )],
            )
            .unwrap();
            wait.ready = true;
            wait.ready_event_ids.push("ready-peer".into());
            goal.work_wait = Some(wait);
        } else {
            let mut malformed = session.conversation[0].data_envelope.clone().unwrap();
            malformed.envelope_id.clear();
            session.conversation[call].data_envelope = Some(malformed);
            assert!(
                crate::conversation_attachment::model_read::release_consumed(
                    &mut session.conversation.clone(),
                    &Default::default()
                )
                .is_err()
            );
        }
        *store.inner.borrow_mut() = Some(session.clone());
        let model = ScriptModel {
            turns: RefCell::new(
                [tool_use_args(
                    "control",
                    "goal_control",
                    r#"{"decision":"continue","message":"Completed the read"}"#,
                )]
                .into(),
            ),
            requests: Default::default(),
        };
        let tools = RecordingTools {
            calls: Default::default(),
            reply: String::new(),
        };
        let registry = crate::goal_tools::registry();
        let clock = || "2026-06-20T00:00:01Z".to_string();
        let outcome = run_preclaimed_goal_slice(
            &deps(&store, &model, &tools, &registry, &clock),
            session,
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, LoopOutcome::GoalControlled { .. }));
        assert_eq!(store.goal_ends.borrow().len(), 1);
        assert!(!page_is_released(&store));
    }
}

#[tokio::test]
async fn goal_control_keeps_earlier_pages_while_its_thinking_prefix_is_bound() {
    use crate::replay::{ProviderReplayEnvelope, ReplayCodec, ReplayDisposition};
    let mut turn = tool_use_args(
        "control",
        "goal_control",
        r#"{"decision":"continue","message":"Read the first group"}"#,
    );
    turn.provider_meta.data_envelope = crate::model_message_labels::model_bound_user_message(
        "model-response".into(),
        "Read the first group".into(),
        crate::agent_loop::tests::scheduled_continuation::scheduled_policy().destination,
    )
    .unwrap()
    .data_envelope;
    turn.provider_meta.replay = Some(ReplayDisposition::Present {
        envelope: ProviderReplayEnvelope::new(
            ReplayCodec::AnthropicContentBlocks,
            SourceContextKey::derive(WireProtocol::AnthropicMessages, "anthropic", "model", "1"),
            serde_json::json!([{"type":"thinking","thinking":"synthetic","signature":"test"}]),
        ),
    });
    let (outcome, store, _) = run_script(vec![turn], false).await;
    assert!(matches!(outcome, LoopOutcome::GoalControlled { .. }));
    assert!(!page_is_released(&store));
}

#[tokio::test]
async fn normal_background_work_can_continue_and_wait_without_model_task_ids() {
    for decision in ["continue", "wait"] {
        let (outcome, store, requests) = run_script(
            vec![tool_use_args(
                "control",
                "goal_control",
                &serde_json::json!({"decision":decision,"message":"Next step"}).to_string(),
            )],
            true,
        )
        .await;
        assert!(matches!(outcome, LoopOutcome::GoalControlled { .. }));
        let ends = store.goal_ends.borrow();
        if decision == "wait" {
            let GoalSegmentEnd::Control(crate::goal::GoalControl::WaitForWork { wait, .. }) =
                &ends[0]
            else {
                panic!("native wait missing")
            };
            assert_eq!(wait.members[0].action_request_id, "task");
        }
        let schema = &requests[0]
            .tools
            .iter()
            .find(|tool| tool.name == "goal_control")
            .unwrap()
            .parameters_schema;
        assert_eq!(
            schema["required"],
            serde_json::json!(["decision", "message"])
        );
    }
}

#[tokio::test]
async fn an_early_complete_is_a_correctable_tool_result() {
    let (outcome, store, requests) = run_script(
        vec![
            tool_use_args(
                "complete",
                "goal_control",
                r#"{"decision":"complete","message":"done"}"#,
            ),
            tool_use_args(
                "wait",
                "goal_control",
                r#"{"decision":"wait","message":"Wait for results"}"#,
            ),
        ],
        true,
    )
    .await;
    assert!(matches!(
        outcome,
        LoopOutcome::GoalControlled {
            control: crate::goal::GoalControl::WaitForWork { .. },
            ..
        }
    ));
    assert_eq!(store.goal_ends.borrow().len(), 1);
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|message| message.text.contains("goal_dependencies_pending"))
    );
}

#[tokio::test]
async fn ordinary_text_with_background_work_does_not_infer_a_wait() {
    let (outcome, store, _) = run_script(
        vec![
            answer("Should I change the target?"),
            answer("Please clarify"),
        ],
        true,
    )
    .await;
    assert!(matches!(outcome, LoopOutcome::Answered(_)));
    assert_eq!(
        *store.goal_ends.borrow(),
        vec![GoalSegmentEnd::Pause(
            crate::goal::GoalPauseReason::NeedsNextStep
        )]
    );
}

#[tokio::test]
async fn normal_step_limit_yields_without_claiming_a_goal_completed() {
    let (mut store, mut session) = fixture(true);
    seed_goal_page(&mut session, &mut store);
    session.current_turn_steps = 1;
    let model = ScriptModel {
        turns: RefCell::new(vec![].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = crate::goal_tools::registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut dependencies = deps(&store, &model, &tools, &registry, &clock);
    dependencies.max_steps_per_turn = 1;
    let outcome = run_preclaimed_goal_slice(&dependencies, session, &mut NullTurnSink)
        .await
        .unwrap();
    assert_eq!(outcome, LoopOutcome::GoalYielded);
    assert!(!page_is_released(&store));
    assert_eq!(*store.goal_ends.borrow(), vec![GoalSegmentEnd::Yield]);
    assert!(model.requests.borrow().is_empty());
}

#[tokio::test]
async fn the_current_complete_call_is_not_its_own_pending_dependency() {
    let mut turn = tool_use_args(
        "complete",
        "goal_control",
        r#"{"decision":"complete","message":"Verified report finished"}"#,
    );
    turn.text = "The report is verified".into();
    turn.provider_meta.data_envelope = crate::model_message_labels::model_bound_user_message(
        "model-response".into(),
        turn.text.clone(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope;
    let (outcome, store, _) = run_script(vec![turn], false).await;
    let mut session = store.inner.borrow().as_ref().unwrap().clone();
    let durable = session.encode_json_for_storage().unwrap();
    session = PersistedAgentSession::decode_json(&durable).unwrap();
    assert!(
        session
            .conversation
            .iter()
            .find(|m| m.message_id == "read-result")
            .unwrap()
            .attachment_read
            .as_ref()
            .unwrap()
            .released
    );
    let copy = session.conversation.last().unwrap().message_id.clone();
    assert_eq!(
        crate::goal_projection::display_summary_ids(&session.conversation),
        [copy.clone()].into()
    );
    let mut other_source = session.conversation.clone();
    other_source
        .last_mut()
        .unwrap()
        .data_envelope
        .as_mut()
        .unwrap()
        .provenance
        .source_envelope_ids = vec!["another-model-response".into()];
    assert!(crate::goal_projection::display_summary_ids(&other_source).is_empty());
    let mut other_call = session.conversation.clone();
    let receipt = other_call
        .iter_mut()
        .rev()
        .find(|m| m.role == ChatRole::Tool)
        .unwrap();
    receipt.tool_call_id = Some("sibling".into());
    assert!(crate::goal_projection::display_summary_ids(&other_call).is_empty());
    let basis = session.context_usage_basis.as_ref().unwrap();
    let with_display = basis.usage(&session.conversation).unwrap();
    let without_display = basis
        .usage(&session.conversation[..session.conversation.len() - 1])
        .unwrap();
    assert_eq!(with_display.used_tokens, without_display.used_tokens);
    let issuer = session
        .conversation
        .iter()
        .find(|m| m.tool_calls.iter().any(|c| c.id == "complete"))
        .unwrap()
        .message_id
        .clone();
    assert!(
        session
            .context_protection_set()
            .protected_message_ids
            .contains(&issuer)
    );
    assert!(
        !session
            .context_protection_since(Some((&copy, false)))
            .protected_message_ids
            .contains(&issuer)
    );
    let mut repeated = session.clone();
    let index = repeated
        .conversation
        .iter()
        .position(|m| m.message_id == issuer)
        .unwrap();
    let mut old_batch = repeated.conversation[index..].to_vec();
    for message in &mut old_batch {
        message.message_id.insert_str(0, "old-");
    }
    repeated.conversation.splice(index..index, old_batch);
    let protected = repeated.context_protection_since(Some((&issuer, false)));
    assert!(protected.protected_message_ids.contains(&issuer));
    assert!(
        !protected
            .protected_message_ids
            .contains(&format!("old-{issuer}"))
    );
    assert!(!protected.protected_tool_call_ids.contains("complete"));
    session.conversation.push(ChatMessage::text(
        "ordinary",
        ChatRole::Assistant,
        "Verified report finished",
    ));
    assert_eq!(
        crate::goal_projection::display_summary_ids(&session.conversation),
        [copy].into()
    );
    assert!(
        !session
            .context_protection_set()
            .protected_message_ids
            .contains(&issuer)
    );
    assert!(matches!(
        outcome,
        LoopOutcome::GoalControlled {
            control: crate::goal::GoalControl::Complete { .. },
            ..
        }
    ));
}

struct FailingModel(AgentErrorKind);
#[async_trait(?Send)]
impl ModelSeam for FailingModel {
    fn model_output_token_limit(&self, _: &ModelRequest) -> Result<i64, AgentError> {
        Ok(128_000)
    }
    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        ScriptModel {
            turns: RefCell::new(vec![].into()),
            requests: Rc::new(RefCell::new(vec![])),
        }
        .context_policy(requirements)
        .await
    }
    async fn call(&self, _: ModelRequest, _: &mut dyn TurnSink) -> Result<ModelTurn, AgentError> {
        Err(AgentError {
            kind: self.0,
            message: "model not available".into(),
            retryable: self.0 == AgentErrorKind::ModelUnavailable,
            safe_for_model: true,
            error_code: None,
        })
    }
}

#[tokio::test]
async fn normal_background_work_keeps_model_errors_out_of_recovery() {
    for kind in [
        AgentErrorKind::ModelUnavailable,
        AgentErrorKind::ModelRejected,
    ] {
        let (mut store, mut session) = fixture(true);
        seed_goal_page(&mut session, &mut store);
        let model = FailingModel(kind);
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let registry = crate::goal_tools::registry();
        let clock = || "2026-06-20T00:00:01Z".to_string();
        assert!(
            run_preclaimed_goal_slice(
                &deps(&store, &model, &tools, &registry, &clock),
                session,
                &mut NullTurnSink
            )
            .await
            .is_err()
        );
        let ends = store.goal_ends.borrow();
        assert!(!page_is_released(&store));
        if kind == AgentErrorKind::ModelUnavailable {
            assert!(matches!(ends[0], GoalSegmentEnd::WaitForModel { .. }));
        } else {
            assert_eq!(ends[0], GoalSegmentEnd::BlockModel);
        }
        assert_eq!(
            store
                .inner
                .borrow()
                .as_ref()
                .unwrap()
                .execution_state
                .tasks()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn a_missing_goal_control_correction_is_not_a_normal_step_yield() {
    let (store, session) = fixture(true);
    let model = ScriptModel {
        turns: RefCell::new(vec![answer("Waiting for work")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = crate::goal_tools::registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let mut dependencies = deps(&store, &model, &tools, &registry, &clock);
    dependencies.max_steps_per_turn = 1;
    let outcome = run_preclaimed_goal_slice(&dependencies, session, &mut NullTurnSink)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        LoopOutcome::Answered(_) | LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget)
    ));
    assert_eq!(
        *store.goal_ends.borrow(),
        vec![GoalSegmentEnd::Pause(
            crate::goal::GoalPauseReason::NeedsNextStep
        )]
    );
}

#[tokio::test]
async fn a_ready_receipt_is_included_once_without_a_formatting_marker() {
    let (store, mut session) = fixture(false);
    let mut wait = crate::goal_continuation::GoalWorkWait::new(
        store.goal.borrow().as_ref().unwrap(),
        &session,
        "wait",
        vec![crate::session::ActionIdentity::agent_exec(
            1,
            "task",
            "generation",
        )],
    )
    .unwrap();
    wait.ready = true;
    wait.ready_event_ids = vec!["receipt".into()];
    store.goal.borrow_mut().as_mut().unwrap().work_wait = Some(wait);
    let mut receipt = crate::model_message_labels::model_bound_user_message(
        "receipt".into(),
        "Result verified".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    receipt.role = ChatRole::UntrustedOutput;
    receipt.background_task_id = Some("task".into());
    assert!(receipt.pending_delivery_format.is_none());
    session.conversation.push(receipt);
    let model = ScriptModel {
        turns: RefCell::new(
            vec![tool_use_args(
                "continue",
                "goal_control",
                r#"{"decision":"continue","message":"Process result"}"#,
            )]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = crate::goal_tools::registry();
    let clock = || "2026-06-20T00:00:01Z".to_string();
    let outcome = run_preclaimed_goal_slice(
        &deps(&store, &model, &tools, &registry, &clock),
        session,
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert!(matches!(outcome, LoopOutcome::GoalControlled { .. }));
    assert_eq!(
        model.requests.borrow()[0]
            .messages
            .iter()
            .filter(|message| message.message_id == "receipt")
            .count(),
        1
    );
}

#[test]
fn an_attachment_page_with_a_reused_device_call_id_is_not_goal_progress() {
    let (mut store, mut session) = fixture(false);
    session.conversation.push(ChatMessage::agent_tool_calls(
        "old",
        "",
        vec![ToolCallRef {
            id: "read".into(),
            name: "inspect".into(),
            arguments_json: "{}".into(),
        }],
    ));
    session.conversation.push(ChatMessage::tool_result(
        "old-result",
        "read",
        "real device evidence",
    ));
    let old = session
        .conversation
        .iter()
        .map(|m| m.message_id.clone())
        .collect();
    seed_goal_page(&mut session, &mut store);
    let registry = [read_tool("inspect", Capability::SystemReadInfo)];
    assert!(settled_goal_result_fingerprints(&session, &registry, &old).is_empty());
    crate::conversation_attachment::model_read::release_consumed(
        &mut session.conversation,
        &Default::default(),
    )
    .unwrap();
    assert!(settled_goal_result_fingerprints(&session, &registry, &old).is_empty());
}

#[tokio::test]
async fn owner_question_goal_waits_on_the_original_call_and_deadline() {
    let (store, session) = fixture(false);
    let model = ScriptModel {
        turns: RefCell::new(
            [tool_use_args(
                "q",
                "ask_user",
                r#"{"questions":[{"question":"Which zone?"}]}"#,
            )]
            .into(),
        ),
        requests: Default::default(),
    };
    let tools = RecordingTools {
        calls: Default::default(),
        reply: String::new(),
    };
    let mut registry = crate::goal_tools::registry();
    registry.extend(crate::owner_question::registry());
    let clock = || "2026-06-20T00:00:01Z".to_owned();
    let out = run_preclaimed_goal_slice(
        &deps(&store, &model, &tools, &registry, &clock),
        session,
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let LoopOutcome::DecisionRequested { pause } = out else {
        panic!("{out:?}")
    };
    let stored = store.inner.borrow();
    let wait = stored.as_ref().unwrap().owner_question.as_ref().unwrap();
    assert_eq!(
        wait.view.deadline_unix_ms,
        Some(pause.requested_at_unix_ms + 60_000)
    );
    assert_eq!(wait.goal.as_ref().unwrap().goal_id, "goal");
    assert!(
        matches!(&store.goal_ends.borrow()[0],GoalSegmentEnd::Control(crate::goal::GoalControl::Wait{reason:crate::goal::GoalWaitReason::OwnerQuestion,reference_id}) if reference_id==&pause.id)
    );
    assert_eq!(model.requests.borrow().len(), 1);
}
