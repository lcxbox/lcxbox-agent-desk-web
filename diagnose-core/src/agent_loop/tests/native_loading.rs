use super::*;

pub(super) struct LoadingModel {
    pub(super) protocol: WireProtocol,
    pub(super) native: bool,
    pub(super) inner: ScriptModel,
}

#[async_trait(?Send)]
impl ModelSeam for LoadingModel {
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.inner.model_output_token_limit(request)
    }

    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<crate::model_context::PinnedContextPolicy, AgentError> {
        let mut policy = self.inner.context_policy(requirements).await?;
        policy.source_context_key = SourceContextKey::derive(self.protocol, "test", "test", "test");
        policy.native_tool_loading = self.native;
        policy.wire_protocol = Some(self.protocol);
        Ok(policy)
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError> {
        self.inner.call(request, sink).await
    }
}

#[tokio::test]
async fn repeated_loading_keeps_the_static_prefix_in_all_five_modes() {
    for (protocol, native) in [
        (WireProtocol::OpenAiChatCompletions, false),
        (WireProtocol::AnthropicMessages, false),
        (WireProtocol::AnthropicMessages, true),
        (WireProtocol::OpenAiResponses, false),
        (WireProtocol::OpenAiResponses, true),
    ] {
        let providers = crate::ai_agent::ai_agent_provider_registry();
        let inventory = providers
            .providers()
            .flat_map(|p| {
                p.capabilities.iter().map(|c| {
                    crate::capability_availability::CapabilityAvailability {
                        provider_id: p.wire.provider_id.clone(),
                        capability_id: c.wire.capability_id.clone(),
                        tool_name: c.tool_spec.name.clone(),
                        compiled: true,
                        enabled: true,
                        connected: true,
                        ready: true,
                        reason: None,
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut registry = crate::capability_disclosure::capability_discovery_tool_registry();
        registry.extend(crate::schedule::proposal::registry());
        registry.push(
            providers
                .capability_for_tool("read_system_info")
                .unwrap()
                .registered_tool(),
        );
        let mut session = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-12-10T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        let store = MemSession {
            inner: RefCell::new(Some(session)),
            ..Default::default()
        };
        let load = |id| {
            tool_use_args(
                id,
                "describe_tools",
                r#"{"tool_names":["request_scheduled_task"]}"#,
            )
        };
        let requests = Rc::new(RefCell::new(vec![]));
        let model = LoadingModel {
            protocol,
            native,
            inner: ScriptModel {
                requests: requests.clone(),
                turns: RefCell::new([load("first"), load("again"), answer("done")].into()),
            },
        };
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-12-10T00:00:01Z".to_string();
        let mut d = deps(&store, &model, &tools, &registry, &clock);
        let locale = if protocol == WireProtocol::OpenAiResponses {
            "en-US"
        } else {
            "zh-CN"
        };
        d.response_locale = Some(locale.into());
        d.system_prompt = crate::ai_agent::build_ai_agent_system_message(None);
        d.provider_registry = Some(&providers);
        d.capability_inventory = Some(&inventory);
        run_agent_turn(
            &d,
            claim(),
            ChatMessage::text("u1", ChatRole::User, "schedule check"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        let mut policy = model.context_policy(Default::default()).await.unwrap();
        let requests = requests.borrow();
        assert_eq!(requests.len(), 3);
        for request in &*requests {
            let marker = format!("BCP-47 locale {locale}");
            assert_eq!(
                request
                    .messages
                    .iter()
                    .map(|m| m.text.matches(&marker).count())
                    .sum::<usize>(),
                1
            );
            assert!(!request.messages[0].text.contains(&marker));
        }
        // The real loop may change declarations once on a successful load.
        // Asking again for the same tool must leave both prefix layers intact.
        assert!(
            !requests[0]
                .tools
                .iter()
                .any(|t| t.name == "request_scheduled_task")
        );
        assert!(
            requests[1]
                .tools
                .iter()
                .any(|t| t.name == "request_scheduled_task")
        );
        assert_eq!(requests[1].tools, requests[2].tools);
        assert_eq!(requests[1].messages[0], requests[2].messages[0]);
        let stored = store.inner.borrow();
        let session = stored.as_ref().unwrap();
        let json = session.encode_json_for_storage().unwrap();
        let decoded = PersistedAgentSession::decode_json(&json).unwrap();
        assert_eq!(
            decoded.tool_views.len(),
            usize::from(protocol != WireProtocol::OpenAiChatCompletions)
        );
        policy.preserve_history = true;
        if !native {
            assert!(requests.iter().all(|req| req.native_tools.is_none()));
            assert!(!requests[0].messages[0].text.contains("tool_search"));
            policy.native_tool_loading = true;
            policy.platform_context_policy_revision += 1;
            assert!(!crate::native_tools::enabled(&decoded, &policy, true));
            policy.profile_revision += 1;
            assert_eq!(
                crate::native_tools::enabled(&decoded, &policy, true),
                protocol != WireProtocol::OpenAiChatCompletions
            );
            continue;
        }
        let initial = requests[0].native_tools.as_ref().unwrap();
        assert!(initial.results.is_empty());
        assert!(initial.initial.iter().any(|t| t == "describe_tools"));
        let search = protocol == WireProtocol::OpenAiResponses;
        assert_eq!(requests[0].messages[0].text.contains("tool_search"), search);
        assert_eq!(
            requests[0]
                .messages
                .iter()
                .any(|m| m.text.contains("tool_search_example")),
            search
        );
        for (index, req) in requests.iter().enumerate().skip(1) {
            assert_eq!(req.messages[0], requests[0].messages[0]);
            let native = req.native_tools.as_ref().unwrap();
            assert_eq!(native.initial, initial.initial, "{:?}", native.reason);
            assert_eq!(native.results.len(), 1);
            assert_eq!(native.results[0].names, ["request_scheduled_task"]);
            assert_eq!(native.results[0].call_id, "first");
            assert_eq!(native.added, usize::from(index == 1));
        }
        policy.native_tool_loading = false;
        assert!(crate::native_tools::enabled(&decoded, &policy, true));
        policy.platform_context_policy_revision += 1;
        assert!(crate::native_tools::enabled(&decoded, &policy, true));
        let mut continued = requests[2].clone();
        continued.native_tools = Some(crate::native_tools::NativeTools::seed(
            search,
            &continued.tools,
            &decoded,
            &policy,
        ));
        crate::native_tools::assemble(&mut continued, &decoded, &policy.key(), None);
        assert_eq!(continued.native_tools, requests[2].native_tools);
        assert_eq!(continued.messages[0], requests[2].messages[0]);
        policy.profile_revision += 1;
        assert!(!crate::native_tools::enabled(&decoded, &policy, true));
        policy.source_context_key = SourceContextKey::derive(protocol, "another", "test", "test");
        assert!(!crate::native_tools::enabled(&decoded, &policy, true));
        policy.native_tool_loading = true;
        assert!(!crate::native_tools::enabled(&decoded, &policy, false));
        policy.anthropic_prefix_binding = true;
        assert!(!crate::native_tools::enabled(&decoded, &policy, true));
    }
}

#[test]
fn replay_release_waits_for_every_policy_and_survives_compaction_rollback() {
    use crate::model_context::{PinnedContextPolicy, compacted_history_for_test};
    use crate::native_tools::{NativeTools, candidate, commit, replay_needed};
    let (mut conversation, mut state) = compacted_history_for_test(
        "turn",
        r#"{"goals":[{"text":"An earlier goal was recorded.","source_message_ids":["old-a"]}]}"#,
    );
    let mut session =
        PersistedAgentSession::new("run", "owner", "device", 1, scope(), "2026-12-10T00:00:00Z");
    let source =
        SourceContextKey::derive(WireProtocol::AnthropicMessages, "first", "model", "model");
    let first_uncovered = conversation.len();
    conversation.push(ChatMessage::text(
        "later",
        ChatRole::Assistant,
        "after compression",
    ));
    for message in &mut conversation {
        message.replay_disposition = Some(ReplayDisposition::NotRequired {
            source_context_key: source.clone(),
        });
    }
    session.conversation = conversation;
    let mut policy =
        PinnedContextPolicy::checkpoint_summary(source.clone(), 1, TEST_MODEL_CONTEXT_BYTES, 1)
            .unwrap();
    policy.preserve_history = true;
    policy.wire_protocol = Some(WireProtocol::AnthropicMessages);
    policy.native_tool_loading = true;
    let mut request = ModelRequest::text_only(Vec::new(), ResponseFormatSpec::None);
    request.native_tools = Some(Box::new(NativeTools::default()));
    state.entries[0].policy_key = policy.key();
    session.model_context_state = state;
    commit(&mut session, candidate(&policy, &request), "first");
    assert!(!replay_needed(&session, 0));
    assert!(!replay_needed(&session, 1));
    assert!(replay_needed(&session, first_uncovered));
    let first = policy.clone();
    policy.platform_context_policy_revision += 1;
    let mut other = session.model_context_state.entries[0].clone();
    other.policy_key = policy.key();
    other.checkpoint = None;
    session.model_context_state.entries.push(other);
    commit(&mut session, candidate(&policy, &request), "second");
    assert!(replay_needed(&session, 0));
    let before = session.clone_boxed();
    session.model_context_state.entries[1].checkpoint =
        session.model_context_state.entries[0].checkpoint.clone();
    assert!(!replay_needed(&session, 0));
    assert!(replay_needed(&before, 0));
    assert!(replay_needed(&session, first_uncovered));
    assert!(crate::native_tools::enabled(&session, &first, false));
    policy.source_context_key =
        SourceContextKey::derive(WireProtocol::AnthropicMessages, "second", "model", "model");
    assert!(!crate::native_tools::enabled(&session, &policy, false));
}
