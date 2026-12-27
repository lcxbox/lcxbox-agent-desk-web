use super::*;
use crate::{model_egress::ModelEgressPolicy, model_message_labels::model_bound_user_message};
use desk_agent_protocol::data_lineage::DestinationIdentity;

struct StrictCompressionModel {
    inner: CompressionScriptModel,
    policy: RefCell<ModelEgressPolicy>,
    expire_after_compression: bool,
}

#[async_trait(?Send)]
impl ModelSeam for StrictCompressionModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        Ok(request
            .caller_output_hard_cap
            .unwrap_or(128_000)
            .min(128_000))
    }

    fn model_egress_policy(&self) -> Result<Option<ModelEgressPolicy>, AgentError> {
        Ok(Some(self.policy.borrow().clone()))
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        self.inner.context_policy(requirements).await
    }

    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        self.inner
            .context_compression_provenance(turn_id, created_at)
    }

    async fn audit_context_compression(
        &self,
        outcome: crate::seam::ContextCompressionAuditOutcome,
    ) {
        self.inner.audit_context_compression(outcome).await;
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        let is_compression =
            request.use_case == crate::model_profile::ModelUseCase::ContextCompression;
        let authorized = self.policy.borrow().authorize_request(request).unwrap();
        let mut turn = self.inner.call(authorized.request, sink).await?;
        turn.provider_meta.data_envelope = Some(
            self.policy
                .borrow()
                .derive_model_output_envelope(&turn, &authorized.input_envelopes)
                .unwrap(),
        );
        if is_compression && self.expire_after_compression {
            self.policy.borrow_mut().now_unix_ms += 400_000;
        }
        Ok(turn)
    }
}

#[tokio::test]
async fn strict_compression_loop_keeps_authorized_summaries_after_time_advances() {
    for (unlabeled_history, expire_after_compression, expected_calls) in
        [(false, false, 2), (true, false, 0), (false, true, 2)]
    {
        let policy = ModelEgressPolicy {
            destination: DestinationIdentity::Model {
                connection_id: "test".into(),
                connection_revision: 1,
                model_id: "test".into(),
                profile_revision: 1,
            },
            selected_source_tools: Default::default(),
            export_authorization_id: "send".into(),
            now_unix_ms: 1000,
            byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
            permission_resume: false,
        };
        let user = |id: &str, size: usize| {
            model_bound_user_message(id.into(), "x".repeat(size), policy.destination.clone())
                .unwrap()
        };
        let sess = MemSession::default();
        let mut existing = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-06-19T00:00:00Z",
        );
        let mut old_b = user("old-b", 12_000 * 4);
        old_b.role = ChatRole::Assistant;
        existing.conversation = vec![user("old-a", 2000 * 4), old_b];
        if unlabeled_history {
            existing.conversation[0].data_envelope = None;
        }
        *sess.inner.borrow_mut() = Some(existing);
        let current = user("current", 2000 * 4);
        let requests = Rc::new(RefCell::new(Vec::new()));
        let audits = Rc::new(RefCell::new(Vec::new()));
        let mut compression_turn =
            answer(r#"{"goals":[{"text":"Earlier goal","source_message_ids":["old-a"]}]}"#);
        compression_turn.usage = crate::chat::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..Default::default()
        };
        let model = StrictCompressionModel {
            inner: CompressionScriptModel {
                turns: RefCell::new([Ok(compression_turn), Ok(answer("done"))].into()),
                requests: requests.clone(),
                audits: audits.clone(),
                source: SourceContextKey::derive(
                    WireProtocol::OpenAiChatCompletions,
                    "test",
                    "test",
                    "test",
                ),
                max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 6,
            },
            policy: RefCell::new(policy),
            expire_after_compression,
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let reg = vec![read_tool("sysinfo", Capability::SystemReadInfo)];
        let clock = || "2026-06-20T00:00:01Z".into();
        let mut loop_deps = deps(&sess, &model, &tools, &reg, &clock);
        loop_deps.system_prompt = ChatMessage::public_system("sys", "s".repeat(10_000));
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let outcome = run_agent_turn(&loop_deps, claim(), current, &mut sink).await;
        assert_eq!(requests.borrow().len(), expected_calls);
        let stored = sess.inner.borrow();
        let stored = stored.as_ref().unwrap();
        if expected_calls == 2 {
            assert_eq!(outcome.unwrap(), LoopOutcome::Answered("done".into()));
            assert!(stored.model_context_state.entries.iter().any(|entry| {
                entry
                    .checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.v1().lineage.is_some())
            }));
            assert!(
                requests.borrow()[1]
                    .messages
                    .iter()
                    .any(|message| message.role == ChatRole::ContextSummary
                        && message.data_envelope.is_some())
            );
            assert_eq!(sink.0.borrow().as_str(), "done");
        } else {
            assert!(outcome.is_err());
            assert!(stored.model_context_state.entries.is_empty());
            assert!(sink.0.borrow().is_empty());
            assert_eq!(stored.current_turn_steps, 0);
            if expire_after_compression {
                assert_eq!(stored.current_turn_tokens.output_tokens, Some(5));
            }
        }
    }
}

#[tokio::test]
async fn a_proposal_the_server_cannot_build_is_reported_as_server_text() {
    let policy = ModelEgressPolicy {
        destination: DestinationIdentity::Model {
            connection_id: "test".into(),
            connection_revision: 1,
            model_id: "test".into(),
            profile_revision: 1,
        },
        selected_source_tools: Default::default(),
        export_authorization_id: "send".into(),
        now_unix_ms: 1000,
        byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
        permission_resume: false,
    };
    let current = model_bound_user_message(
        "current".into(),
        "inspect it".into(),
        policy.destination.clone(),
    )
    .unwrap();
    let sess = MemSession::default();
    let mut existing = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        exec_scope(),
        "2026-06-19T00:00:00Z",
    );
    existing.surface = crate::session::AgentSessionSurface::AiAgent;
    existing.input_revision = 1;
    existing.latest_input_seq = 1;
    *sess.inner.borrow_mut() = Some(existing);
    let model = StrictCompressionModel {
        inner: CompressionScriptModel {
            turns: RefCell::new(
                [
                    Ok(tool_use("command-call", "command_run")),
                    Ok(answer("corrected")),
                ]
                .into(),
            ),
            requests: Rc::new(RefCell::new(Vec::new())),
            audits: Rc::new(RefCell::new(Vec::new())),
            source: SourceContextKey::derive(
                WireProtocol::OpenAiChatCompletions,
                "test",
                "test",
                "test",
            ),
            max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS * 4,
        },
        policy: RefCell::new(policy),
        expire_after_compression: false,
    };
    // The host finds no grant, and the registry carries no command policy,
    // so building the proposal for the direct call fails on the server.
    let scripted = tools(vec![ExecOutcome::GrantRequired {
        input_mismatch: false,
    }]);
    let providers = crate::ai_agent::ai_agent_provider_registry();
    let registry = vec![mutating_tool(
        "command_run",
        Capability::CommandRunConfirmed,
    )];
    let clock = || "2026-06-20T00:00:01Z".into();
    let mut loop_deps = exec_deps(&sess, &model, &scripted, &registry, &clock);
    loop_deps.provider_registry = Some(&providers);
    let outcome = run_agent_turn(&loop_deps, exec_claim(), current, &mut NullTurnSink)
        .await
        .unwrap();
    assert_eq!(outcome, LoopOutcome::Answered("corrected".into()));
    let stored = sess.inner.borrow();
    let result = stored
        .as_ref()
        .unwrap()
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("command-call"))
        .unwrap();
    assert_eq!(result.tool_ok, Some(false));
    assert!(
        result.text.contains("no trusted policy context"),
        "{}",
        result.text
    );
    // Building the request read only the call and the registry.
    let label = result.data_envelope.as_ref().unwrap();
    assert!(
        label
            .envelope_id
            .starts_with(crate::model_message_labels::COMPOSED_RESULT_PREFIX),
        "{}",
        label.envelope_id
    );
}
