use super::*;

struct CompletionModel(ScriptModel);

#[async_trait(?Send)]
impl ModelSeam for CompletionModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    fn command_completion_event_id(&self) -> Option<&str> {
        Some("completed-1")
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        assert!(
            !requirements.image_input,
            "old screenshots are not completion inputs"
        );
        crate::model_context::PinnedContextPolicy::checkpoint_summary(
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            1,
            TEST_MODEL_CONTEXT_BYTES,
            1,
        )
        .map_err(model_context_error)
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        assert_eq!(
            request.use_case,
            crate::model_profile::ModelUseCase::Agent,
            "must never compress expired history to interpret a new result"
        );
        assert!(request.tools.is_empty());
        assert!(request.previous_cache_projection.is_none());
        sink.on_text_delta("unvalidated provider bytes");
        self.0.call(request, sink).await
    }
}

#[tokio::test]
async fn exact_completion_bypasses_old_checkpoint_history_and_only_drains_seen_result() {
    check_completion_usage(false, 0).await;
    check_completion_usage(true, 0).await;
}

#[tokio::test]
async fn completion_rejects_text_invocations_and_retries_once_without_streaming_or_dispatch() {
    check_completion_usage(true, 1).await;
    check_completion_usage(true, 2).await;
}

struct NoProvisionalText;
impl TurnSink for NoProvisionalText {
    fn on_text_delta(&mut self, _: &str) {
        panic!("unvalidated completion must not stream");
    }
}

async fn check_completion_usage(with_usage: bool, invalid_count: usize) {
    let sess = MemSession::default();
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, scope(), "now");
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.chain_id = "original-chain".into();
    session.response_locale = Some("zh-CN".into());
    let user = crate::model_message_labels::model_bound_user_message(
        "user".into(),
        "Find large directories".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
    )
    .unwrap();
    session.conversation.push(ChatMessage::text(
        "old",
        ChatRole::Assistant,
        "expired".repeat(TEST_MODEL_CONTEXT_BYTES),
    ));
    session.conversation.push(user.clone());
    session.conversation[0].image_data_url = Some("data:image/png;base64,old-image".into());
    for index in [1, 2] {
        let event = format!("completed-{index}");
        let mut result = ChatMessage::untrusted_output(
            &event,
            format!("call-{index}"),
            format!("task-{index}"),
            "du completed",
        );
        result.data_envelope = crate::model_message_labels::named_envelope(
            &crate::model_content::ModelContent::builder()
                .unverified(&crate::model_content::Unverified::new(&result.text))
                .build(),
            user.data_envelope.as_ref(),
            &event,
            "exec_command",
            false,
        )
        .unwrap();
        session.conversation.push(result);
        session
            .pending_auto_triggers
            .push(crate::session::PendingWorkTrigger {
                work_id: index,
                kind: crate::session::WorkKind::AgentExec,
                execution_id: format!("generation-{index}"),
                tool_call_id: format!("call-{index}"),
                event_id: event,
                chain_id: session.chain_id.clone(),
                since: "now".into(),
                binding: None,
            });
    }
    let source =
        SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test");
    let mut execution = serde_json::json!({
        "tools":[{"name":"exec_command"}],
        "messages":[{"role":"user","content":user.text}]
    });
    let baseline = crate::prompt_cache::observe(&mut execution, None, b"key", &source).unwrap();
    session.cache_projection = Some(baseline.clone());
    let original_context = session.model_context_state.clone();
    if with_usage {
        let policy = crate::model_context::PinnedContextPolicy::new(
            SourceContextKey::derive(WireProtocol::OpenAiChatCompletions, "test", "test", "test"),
            1,
            TEST_MODEL_CONTEXT_BYTES,
        )
        .unwrap()
        .with_request_overhead_bytes(1024)
        .unwrap();
        session.context_usage_basis = Some(
            crate::context_usage::ContextUsageBasis::observe(
                &session.conversation[..2],
                &session.conversation[..2],
                &policy,
            )
            .with_request_budget(Some(crate::context_usage::ContextRequestBudget {
                total_bytes: TEST_MODEL_CONTEXT_BYTES,
                system_prompt_bytes: 256,
                tool_definitions_bytes: 512,
                other_overhead_bytes: 256,
                skill_bytes: 0,
            })),
        );
    }
    let original_usage = session.context_usage_basis.clone();
    let used_before = original_usage
        .as_ref()
        .map(|basis| basis.usage(&session.conversation).unwrap().used_bytes);
    *sess.inner.borrow_mut() = Some(session);
    let mut turns = std::collections::VecDeque::new();
    for _ in 0..invalid_count {
        turns.push_back(answer(
            "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"exec\">",
        ));
    }
    let mut interpretation = answer("目录统计已完成");
    interpretation.provider_meta.cache_projection = crate::prompt_cache::observe(
        &mut serde_json::json!({"messages":[{"role":"user","content":"du completed"}]}),
        None,
        b"key",
        &source,
    );
    turns.push_back(interpretation);
    let model = CompletionModel(ScriptModel {
        turns: RefCell::new(turns),
        requests: Rc::new(RefCell::new(vec![])),
    });
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-09-05T00:00:00Z".to_string();
    let mut completion_claim = claim();
    completion_claim.trigger_origin = crate::session::TriggerOrigin::WorkCompletion {
        kind: crate::session::WorkKind::AgentExec,
    };
    let outcome = resume_agent_turn(
        &deps(&sess, &model, &tools, &[], &clock),
        completion_claim,
        &mut NoProvisionalText,
    )
    .await;
    if invalid_count == 2 {
        assert!(
            outcome
                .unwrap_err()
                .message
                .contains("No additional command was executed")
        );
        assert_eq!(model.0.requests.borrow().len(), 2);
        assert!(tools.calls.borrow().is_empty());
        assert!(
            !sess
                .inner
                .borrow()
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .any(|m| m.text.contains("DSML"))
        );
        return;
    }
    assert_eq!(
        outcome.unwrap(),
        LoopOutcome::Answered("目录统计已完成".into())
    );
    let requests = model.0.requests.borrow();
    assert_eq!(requests.len(), invalid_count + 1);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.text.contains("No tools are available"))
    );
    if invalid_count == 1 {
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message.text.contains("previous response was discarded"))
        );
    }
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .filter(|message| message.role != ChatRole::System)
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "completed-1", crate::runtime_context::MESSAGE_ID]
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| message.text.contains("locale zh-CN"))
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert_eq!(stored.cache_projection.as_ref(), Some(&baseline));
    execution["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "role":"user","content":"Continue"
        }));
    let resumed = crate::prompt_cache::observe(
        &mut execution,
        stored.cache_projection.as_ref(),
        b"key",
        &source,
    )
    .unwrap();
    assert_eq!(resumed.common_prefix_blocks, baseline.blocks.len());
    assert_eq!(resumed.tools_changed, Some(false));
    assert_eq!(stored.model_context_state, original_context);
    assert_eq!(stored.context_usage_basis, original_usage);
    assert!(stored.context_notices.is_empty());
    if let Some(used_before) = used_before {
        assert!(
            stored
                .context_usage_basis
                .as_ref()
                .unwrap()
                .usage(&stored.conversation)
                .unwrap()
                .used_bytes
                > used_before
        );
    }
    assert_eq!(stored.pending_auto_triggers.len(), 1);
    assert_eq!(stored.pending_auto_triggers[0].event_id, "completed-2");
    assert!(tools.calls.borrow().is_empty());
}

/// The continuation sees the whole conversation and the ordinary tools, including
/// mutating ones, spends automation budget, and drains every result it covered.
#[tokio::test]
async fn work_continuation_keeps_history_and_tools_and_drains_seen_results() {
    let sess = MemSession::default();
    let owner_scope = scope();
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, owner_scope, "now");
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    session.chain_id = "original-chain".into();
    let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
        connection_id: "test".into(),
        connection_revision: 1,
        model_id: "test".into(),
        profile_revision: 1,
    };
    let user = crate::model_message_labels::model_bound_user_message(
        "user".into(),
        "Wait, then open the calculator".into(),
        destination.clone(),
    )
    .unwrap();
    session.conversation.push(user.clone());
    session.conversation.push(ChatMessage::text(
        "earlier-answer",
        ChatRole::Assistant,
        "The wait is running in the background.",
    ));
    let mut result = ChatMessage::untrusted_output("completed-1", "call-1", "task-1", "done");
    result.data_envelope = crate::model_message_labels::named_envelope(
        &crate::model_content::ModelContent::builder()
            .unverified(&crate::model_content::Unverified::new(&result.text))
            .build(),
        user.data_envelope.as_ref(),
        "completed-1",
        "exec_command",
        false,
    )
    .unwrap();
    session.conversation.push(result);
    session
        .pending_auto_triggers
        .push(crate::session::PendingWorkTrigger {
            work_id: 1,
            kind: crate::session::WorkKind::AgentExec,
            execution_id: "generation-1".into(),
            tool_call_id: "call-1".into(),
            event_id: "completed-1".into(),
            chain_id: session.chain_id.clone(),
            since: "now".into(),
            binding: None,
        });
    *sess.inner.borrow_mut() = Some(session);
    let requests = Rc::new(RefCell::new(vec![]));
    let model = ScriptModel {
        turns: RefCell::new([answer("Nothing else remains.")].into()),
        requests: requests.clone(),
    };
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let registry = [mutating_tool("write_it", Capability::SystemInfo)];
    let clock = || "2026-09-05T00:00:00Z".to_string();
    let mut continuation = claim();
    continuation.trigger_origin = crate::session::TriggerOrigin::WorkContinuation;
    let bridge = crate::permission_resume::model_bound_work_completion_resume_message(
        "bridge".into(),
        destination,
        &user.text,
    )
    .unwrap();
    let outcome = resume_agent_turn_after_permission(
        &deps(&sess, &model, &tools, &registry, &clock),
        continuation,
        bridge,
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::Answered("Nothing else remains.".into())
    );
    let requests = requests.borrow();
    let ids = requests[0]
        .messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect::<Vec<_>>();
    for id in ["user", "earlier-answer", "completed-1", "bridge"] {
        assert!(ids.contains(&id), "{id} missing from {ids:?}");
    }
    assert!(requests[0].tools.iter().any(|tool| tool.name == "write_it"));
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|message| message.text.contains("No tools are available"))
    );
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert!(stored.pending_auto_triggers.is_empty());
    assert_eq!(stored.automation_turns_used, 1);
    assert_eq!(stored.chain_id, "original-chain");
    assert_eq!(
        crate::permission_resume::latest_user_requirement(&stored.conversation)
            .unwrap()
            .message_id,
        "user"
    );
}

struct DenyingTools {
    calls: Rc<RefCell<Vec<String>>>,
}

#[async_trait(?Send)]
impl ToolSeam for DenyingTools {
    async fn run_read(&self, _: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        unreachable!("only mutating tools run in this test")
    }

    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        _: &crate::seam::ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.calls.borrow_mut().push(call.name.clone());
        Ok(ExecOutcome::ReviewDenied {
            reason: Box::new(crate::proposal_review::provenance::AiDecisionReason {
                reason: "reviewer refused".into(),
                reason_code: "exceeds_task".into(),
                provenance: crate::proposal_review::provenance::ReviewProvenance {
                    feedback: None,
                    verifiable: true,
                    evidence: Vec::new(),
                    stored: Vec::new(),
                },
            }),
        })
    }
}

/// After two refusals one tool stops reaching the reviewer, a different tool still
/// does, and a new owner input starts over.
#[tokio::test]
async fn repeated_review_denials_stop_that_tool_until_the_owner_replies() {
    let sess = MemSession::default();
    let owner_scope = scope();
    let session = PersistedAgentSession::new("conv", "actor", "device", 1, owner_scope, "now");
    *sess.inner.borrow_mut() = Some(session);
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args("c1", "ui", "{}"),
                tool_use_args("c2", "ui", "{}"),
                tool_use_args("c3", "ui", "{}"),
                tool_use_args("c4", "other", "{}"),
                answer("Please decide how to proceed."),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let calls = Rc::new(RefCell::new(vec![]));
    let tools = DenyingTools {
        calls: calls.clone(),
    };
    let registry = [
        mutating_tool("ui", Capability::SystemInfo),
        mutating_tool("other", Capability::SystemInfo),
    ];
    let clock = || "2026-09-05T00:00:00Z".to_string();
    let start = claim();
    let outcome = run_agent_turn(
        &deps(&sess, &model, &tools, &registry, &clock),
        start,
        ChatMessage::text("user", ChatRole::User, "press the button"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        LoopOutcome::Answered("Please decide how to proceed.".into())
    );
    assert_eq!(*calls.borrow(), vec!["ui", "ui", "other"]);
    let mut stored = sess.inner.borrow().clone().unwrap();
    let blocked = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c3"))
        .unwrap();
    assert!(blocked.text.contains("ask how to proceed"));
    // An unlabelled proposing output cannot vouch for the reviewer's text: the
    // refusal shows the closed code and its guidance, as server text.
    let refused = stored
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("c1"))
        .unwrap();
    assert!(refused.text.contains("reason_code=exceeds_task"));
    assert!(!refused.text.contains("reviewer refused"));
    assert!(
        refused
            .text
            .contains(crate::approval_review::ApprovalReasonCode::ExceedsTask.guidance())
    );
    assert!(
        refused
            .data_envelope
            .as_ref()
            .is_none_or(|label| !label.envelope_id.starts_with("unverified-result-"))
    );
    assert_eq!(stored.review_denials["ui"], 2);
    assert_eq!(stored.review_denials["other"], 1);
    stored.adopt_trigger(crate::session::TriggerOrigin::PermissionDecision, "t2");
    assert_eq!(stored.review_denials["ui"], 2);
    stored.adopt_trigger(crate::session::TriggerOrigin::User, "t3");
    assert!(stored.review_denials.is_empty());
}
