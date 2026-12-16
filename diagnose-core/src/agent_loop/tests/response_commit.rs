use super::*;

#[tokio::test]
async fn failed_response_save_cannot_leak_through_failed_turn_settlement() {
    for (fail_role, load) in [
        (ChatRole::Assistant, false),
        (ChatRole::Assistant, true),
        (ChatRole::Tool, true),
    ] {
        let mut session = PersistedAgentSession::new(
            "conv",
            "actor",
            "device",
            1,
            scope(),
            "2026-12-10T00:00:00Z",
        );
        session.surface = AgentSessionSurface::AiAgent;
        session.conversation.push(ChatMessage::text(
            "prior",
            ChatRole::Assistant,
            "already committed",
        ));
        session
            .thinking_prefix
            .bindings
            .insert("prior".into(), "old".into());
        session.append_subagent_notification(ChatMessage::text(
            "evt",
            ChatRole::SystemEvent,
            "worker reported a result",
        ));
        let store = MemSession {
            inner: RefCell::new(Some(session)),
            advance_version_on_save: true,
            fail_next_role: std::cell::Cell::new(Some(fail_role)),
            ..Default::default()
        };

        let mut turn = if load {
            tool_use_args(
                "load",
                "describe_tools",
                r#"{"tool_names":["request_scheduled_task"]}"#,
            )
        } else {
            answer("uncommitted")
        };
        let protocol = WireProtocol::OpenAiResponses;
        let source = SourceContextKey::derive(protocol, "test", "test", "test");
        turn.usage.input_tokens = Some(123);
        turn.provider_meta.thinking_prefix =
            Some(crate::thinking_context::ThinkingPrefixObservation {
                request_prefix: "new".into(),
                invalidated: ["prior".into()].into(),
            });
        turn.provider_meta.context_observation = Some(Default::default());
        turn.provider_meta.cache_projection = crate::prompt_cache::observe(
            &mut serde_json::json!({"model":"example","input":[],"tools":[]}),
            None,
            b"key",
            &source,
        );
        let model = native_loading::LoadingModel {
            protocol,
            native: true,
            inner: ScriptModel {
                turns: RefCell::new([turn].into()),
                requests: Rc::new(RefCell::new(vec![])),
            },
        };
        let providers = crate::ai_agent::ai_agent_provider_registry();
        let mut registry = crate::capability_disclosure::capability_discovery_tool_registry();
        registry.extend(crate::schedule::proposal::registry());
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let clock = || "2026-12-10T00:00:01Z".to_string();
        let mut d = deps(&store, &model, &tools, &registry, &clock);
        d.system_prompt = crate::ai_agent::build_ai_agent_system_message(None);
        d.provider_registry = Some(&providers);
        d.capability_inventory = Some(&[]);
        let error = run_agent_turn(
            &d,
            claim(),
            ChatMessage::text("u", ChatRole::User, "schedule check"),
            &mut NullTurnSink,
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "synthetic save failure");
        assert!(tools.calls.borrow().is_empty());
        let encoded = store
            .inner
            .borrow()
            .as_ref()
            .unwrap()
            .encode_json_for_storage()
            .unwrap();
        let stored = PersistedAgentSession::decode_json(&encoded).unwrap();
        assert_eq!(stored.turn_state, crate::session::TurnState::Failed);
        assert_eq!(stored.lifetime_steps, 1);
        assert_eq!(stored.lifetime_tokens.input_tokens, Some(123));
        // A receipt failure occurs after a committed model step, so the model
        // response (including seen events) must survive, but the load must not.
        let committed = fail_role == ChatRole::Tool;
        assert_eq!(
            stored
                .conversation
                .iter()
                .any(|m| m.role == ChatRole::Assistant && m.message_id != "prior"),
            committed
        );
        assert_eq!(stored.thinking_prefix.bindings["prior"], "old");
        assert_eq!(stored.tool_views.len(), usize::from(committed));
        assert_eq!(stored.cache_projection.is_some(), committed);
        assert_eq!(stored.latest_model_context.is_some(), committed);
        assert_eq!(stored.context_usage_basis.is_some(), committed);
        assert_eq!(
            stored.thinking_prefix.bindings.len(),
            1 + usize::from(committed)
        );
        assert_eq!(
            stored.thinking_prefix.invalidated.contains("prior"),
            committed
        );
        assert_eq!(stored.pending_model_events.is_empty(), committed);
        assert!(stored.capability_disclosure.loaded_tool_names.is_empty());
        assert!(
            !stored
                .capability_disclosure
                .recent_events
                .contains_key("request_scheduled_task")
        );
        assert!(
            !stored
                .conversation
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some("load") && m.tool_ok == Some(true))
        );
    }
}
