use super::*;

struct SkillModel(ScriptModel);

#[async_trait(?Send)]
impl ModelSeam for SkillModel {
    fn model_egress_policy(
        &self,
    ) -> Result<Option<crate::model_egress::ModelEgressPolicy>, AgentError> {
        Ok(Some(crate::model_egress::ModelEgressPolicy {
            destination: desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "gateway".into(),
                connection_revision: 1,
                model_id: "model".into(),
                profile_revision: 1,
            },
            selected_source_tools: Default::default(),
            export_authorization_id: "export".into(),
            now_unix_ms: 1,
            byte_cap: crate::sink_authorizer::MAX_SINK_BYTES,
            permission_resume: false,
        }))
    }
    fn model_output_token_limit(&self, request: &ModelRequest) -> Result<i64, AgentError> {
        self.0.model_output_token_limit(request)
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

#[tokio::test]
async fn openui_streams_and_replays_without_loading_instructions_or_inventing_samples() {
    use desk_agent_protocol::display::DisplayKind;
    let sessions = MemSession::default();
    let mut seed = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-11-05T00:00:00Z",
    );
    seed.surface = crate::session::AgentSessionSurface::AiAgent;
    *sessions.inner.borrow_mut() = Some(seed);
    let body = r#"Memory
```openui
root = Stack([GeneratedChart("bar","Top","MB",["Used"],[["A",848],["B",831]]),Button("data",1)])
```
```openui
root = Stack([GeneratedChart("pie","Split","GB",["GB"],[["Used",17],["Free",15]]),Form("Next",[["text","Filter","optional",[]]])])
```
```openui
root = Stack([Metrics("msg1",["cpuPct"])])
```"#;
    let model = SkillModel(ScriptModel {
        turns: RefCell::new([answer(body)].into()),
        requests: Rc::new(RefCell::new(vec![])),
    });
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let events = RefCell::new(Vec::new());
    let mut sink =
        crate::stream::StreamingTurnSink::new(|event| events.borrow_mut().push(event), "req");
    let clock = || "2026-11-05T00:00:00Z".to_string();
    let result = run_agent_turn(
        &deps(&sessions, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("user", ChatRole::User, "Plot memory"),
        &mut sink,
    )
    .await
    .unwrap();
    let LoopOutcome::Answered(text) = result else {
        panic!("expected answer")
    };
    assert!(text.contains("Top") && text.contains("Split") && !text.contains("Stack("));
    assert!(tools.calls.borrow().is_empty());
    let requests = model.0.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0]
            .messages
            .iter()
            .any(|m| m.text.contains("GeneratedChart("))
    );
    let saved = sessions.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(saved.skills.uses(saved.input_revision).is_empty());
    let stored = saved.encode_json_for_storage().unwrap();
    let restored = PersistedAgentSession::decode_boxed_json(&stored).unwrap();
    let message = restored.conversation.last().unwrap();
    let parts = crate::openui::Document::project(message, &Default::default());
    let kinds = parts.iter().map(|p| p.kind).collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            DisplayKind::Markdown,
            DisplayKind::Bar,
            DisplayKind::Button,
            DisplayKind::Pie,
            DisplayKind::Form,
            DisplayKind::Unavailable
        ]
    );
    let events = events.borrow();
    let preview = events
        .iter()
        .filter_map(|e| {
            e.display_delta.as_ref().map(|d| {
                assert_eq!(e.message_id.as_ref(), Some(&message.message_id));
                d.part.kind
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(preview, kinds);
}

#[tokio::test]
async fn openui_instructions_follow_the_load_receipt_across_inputs_and_restart() {
    use desk_agent_protocol::display::DisplayKind;
    let sessions = MemSession::default();
    let mut seed = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-11-05T00:00:00Z",
    );
    seed.surface = crate::session::AgentSessionSurface::AiAgent;
    *sessions.inner.borrow_mut() = Some(seed);
    let mut load = tool_use("chart-syntax", crate::tool_names::SKILL_LOAD);
    load.tool_calls[0].arguments_json = r#"{"skill_ref":"bundled/openui"}"#.into();
    let chart = r#"```openui
root = Stack([GeneratedChart("bar","Top","MB",["Used"],[["A",848],["B",831]])])
```"#;
    let model = SkillModel(ScriptModel {
        turns: RefCell::new([load, answer("Ready"), answer(chart)].into()),
        requests: Rc::new(RefCell::new(vec![])),
    });
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-11-05T00:00:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let deps = deps(&sessions, &model, &tools, &[], &clock);
    run_agent_turn(
        &deps,
        claim(),
        ChatMessage::text("start", ChatRole::User, "Load chart instructions"),
        &mut sink,
    )
    .await
    .unwrap();
    let stored = sessions
        .inner
        .borrow()
        .as_ref()
        .unwrap()
        .encode_json_for_storage()
        .unwrap();
    let mut restored = PersistedAgentSession::decode_json(&stored).unwrap();
    restored.input_revision += 1;
    restored
        .begin_focus_epoch(restored.input_revision, [])
        .unwrap();
    *sessions.inner.borrow_mut() = Some(restored);
    let mut follow = claim();
    follow.turn_id = "turn-2".into();
    follow.request_id = Some("next".into());
    run_agent_turn(
        &deps,
        follow,
        ChatMessage::text("next", ChatRole::User, "Plot the data"),
        &mut sink,
    )
    .await
    .unwrap();
    let requests = model.0.requests.borrow();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let messages = &request.messages;
        let receipt = messages
            .iter()
            .position(|m| m.tool_call_id.as_deref() == Some("chart-syntax"))
            .unwrap();
        let instructions = &messages[receipt + 1];
        assert_eq!(instructions.role, ChatRole::SystemEvent);
        assert!(instructions.text.contains("GeneratedChart("));
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.text.contains("GeneratedChart("))
                .count(),
            1
        );
    }
    let saved = sessions.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(saved.skills.uses(saved.input_revision).is_empty());
    let parts =
        crate::openui::Document::project(saved.conversation.last().unwrap(), &Default::default());
    assert!(parts.iter().any(|p| p.kind == DisplayKind::Bar));
}

#[tokio::test]
async fn native_skill_load_persists_first_party_text_and_only_projects_requested_reference() {
    let sessions = MemSession::default();
    let mut seed = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        scope(),
        "2026-11-05T00:00:00Z",
    );
    seed.surface = crate::session::AgentSessionSurface::AiAgent;
    *sessions.inner.borrow_mut() = Some(seed);
    let mut load = tool_use("skill-body", crate::tool_names::SKILL_LOAD);
    load.tool_calls[0].arguments_json =
        serde_json::json!({"skill_ref":"issue-analysis"}).to_string();
    let mut reference = tool_use("skill-reference", crate::tool_names::SKILL_LOAD);
    reference.tool_calls[0].arguments_json =
        serde_json::json!({"skill_ref":"issue-analysis","resource":"references/checklist.md"})
            .to_string();
    let model = SkillModel(ScriptModel {
        turns: RefCell::new([load, reference, answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    });
    let tools = RecordingTools {
        calls: Rc::new(RefCell::new(vec![])),
        reply: "unused".into(),
    };
    let clock = || "2026-11-05T00:00:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let result = run_agent_turn(
        &deps(&sessions, &model, &tools, &[], &clock),
        claim(),
        ChatMessage::text("user", ChatRole::User, "Analyze the selected issue"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(result, LoopOutcome::Answered("done".into()));
    assert!(tools.calls.borrow().is_empty());
    {
        let requests = model.0.requests.borrow();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[0]
                .tools
                .iter()
                .any(|tool| tool.name == crate::tool_names::SKILL_LOAD)
        );
        assert!(
            requests[0]
                .messages
                .iter()
                .any(|message| message.text.contains("SKILL CATALOGUE"))
        );
        assert!(
            !requests[0]
                .messages
                .iter()
                .any(|message| message.text.contains("# Issue analysis"))
        );
        for request in &requests[1..] {
            let receipt = request
                .messages
                .iter()
                .position(|m| m.tool_call_id.as_deref() == Some("skill-body"))
                .unwrap();
            let bodies = request
                .messages
                .iter()
                .enumerate()
                .filter(|(_, m)| m.text.contains("# Issue analysis"))
                .collect::<Vec<_>>();
            assert_eq!(bodies.len(), 1);
            assert_eq!(bodies[0].0, receipt + 1);
            assert_eq!(bodies[0].1.role, ChatRole::SystemEvent);
            let catalogue = |r: &ModelRequest| {
                r.messages
                    .iter()
                    .find(|m| m.message_id == "skill-catalogue")
                    .unwrap()
                    .text
                    .clone()
            };
            assert_eq!(catalogue(request), catalogue(&requests[0]));
        }
        assert!(
            !requests[1]
                .messages
                .iter()
                .any(|message| message.role == ChatRole::UntrustedOutput
                    && message.text.contains("# Investigation and reply checklist"))
        );
        assert!(
            requests[2]
                .messages
                .iter()
                .any(|message| message.role == ChatRole::UntrustedOutput
                    && message.text.contains("# Investigation and reply checklist"))
        );
    }
    let restored = {
        let saved = sessions.inner.borrow();
        let saved = saved.as_ref().unwrap();
        assert!(!saved.skills.uses(saved.input_revision).is_empty());
        assert!(
            !saved
                .conversation
                .iter()
                .any(|message| message.text.contains("# Issue analysis"))
        );
        assert_eq!(
            saved
                .conversation
                .iter()
                .filter(|message| message.role == ChatRole::Tool
                    && message.text.contains("\"status\":\"loaded\""))
                .count(),
            2
        );
        PersistedAgentSession::decode_json(&saved.encode_json_for_storage().unwrap()).unwrap()
    };
    // Production admission advances the input separately from turn claims.
    let mut restored = restored;
    restored.input_revision += 1;
    restored
        .begin_focus_epoch(restored.input_revision, [])
        .unwrap();
    *sessions.inner.borrow_mut() = Some(restored);
    let mut follow = claim();
    follow.turn_id = "turn-2".into();
    follow.request_id = Some("next".into());
    model.0.turns.borrow_mut().push_back(answer("again"));
    run_agent_turn(
        &deps(&sessions, &model, &tools, &[], &clock),
        follow,
        ChatMessage::text("next", ChatRole::User, "Continue"),
        &mut sink,
    )
    .await
    .unwrap();
    let requests = model.0.requests.borrow();
    let last = &requests.last().unwrap().messages;
    assert!(last.iter().any(|m| m.text.contains("No issue access")));
    assert_eq!(
        last.iter()
            .filter(|m| m.text.contains("# Issue analysis"))
            .count(),
        1
    );
    assert!(
        !last
            .iter()
            .any(|m| m.text.contains("# Investigation and reply checklist"))
    );
    assert!(
        sessions
            .inner
            .borrow()
            .as_ref()
            .unwrap()
            .skills
            .uses(sessions.inner.borrow().as_ref().unwrap().input_revision)
            .is_empty()
    );
}

#[tokio::test]
async fn pure_action_preview_completes_without_a_device_executor_on_both_entries() {
    for device in ["", "device"] {
        let sessions = MemSession::default();
        let mut seed =
            PersistedAgentSession::new("conv", "actor", device, 1, scope(), "2026-11-05T00:00:00Z");
        seed.adopt_client_metadata(
            Some("client-conversation"),
            crate::session::AgentSessionSurface::AiAgent,
        );
        seed.input_revision = 1;
        seed.begin_focus_epoch(1, Vec::new()).unwrap();
        seed.bind_agent_input_targets(&[]).unwrap();
        let app = serde_json::json!({"token":"app","snapshot_id":"ui","object_kind":"application"});
        let target =
            serde_json::json!({"token":"button","snapshot_id":"ui","object_kind":"ui_element"});
        let node = |reference: serde_json::Value, role: &str| serde_json::json!({"object_ref":reference,"parent_index":null,"role":role,"name":"Calendar","value":null,"is_protected":false,"enabled":"enabled","supported_actions":["invoke"],"location":{"status":"unavailable"}});
        seed.conversation = crate::result_model_ids::tests::evidence(
            "desktop_inspect_ui",
            "ui-read",
            serde_json::json!({"query":"Calendar"}),
            serde_json::json!({"ReadContext":{"DesktopUiInspect":{"snapshot_id":"ui","application_token":"app","adapter":{"kind":"macos_accessibility","version":crate::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION},"nodes":[node(app,"application"),node(target,"button")],"truncated":false}}}),
        );
        for message in &mut seed.conversation {
            if message.role == ChatRole::Assistant {
                message.replay_disposition = tool_meta().replay;
            } else if message.role == ChatRole::Tool {
                message.tool_ok = Some(true);
                message
                    .data_envelope
                    .as_mut()
                    .unwrap()
                    .provenance
                    .source_object_id = Some(format!("{device}:ui-read"));
            }
            if let Some(label) = message.data_envelope.as_mut() {
                label.allowed_destinations = vec![
                    desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                        connection_id: "gateway".into(),
                        connection_revision: 1,
                        model_id: "model".into(),
                        profile_revision: 1,
                    },
                ];
            }
        }
        seed.ui_references.observe(&seed.conversation).unwrap();
        *sessions.inner.borrow_mut() = Some(seed);
        let mut preview = tool_use("preview", crate::tool_names::DESKTOP_PREVIEW_ACTION);
        preview.tool_calls[0].arguments_json = serde_json::json!({"risk":"low","reversible":true,"data_egress":false,"actions":[{"target_id":"e1","action":{"adapter":"ui_in_application","action":{"action":{"kind":"invoke"}}},"before_summary":"Button observed","after_intent":"requested change","verification":"Read panel state"}]}).to_string();
        let model = SkillModel(ScriptModel {
            turns: RefCell::new([preview, answer("done")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        });
        let tools = RecordingTools {
            calls: Rc::new(RefCell::new(vec![])),
            reply: "unused".into(),
        };
        let registry = crate::agent_policy::targetless_web_internal_tools();
        let clock = || "2026-11-05T00:00:00Z".to_string();
        let mut params = claim();
        params.device_id = device.into();
        assert_eq!(
            run_agent_turn(
                &deps(&sessions, &model, &tools, &registry, &clock),
                params,
                ChatMessage::text("user", ChatRole::User, "Preview the requested change"),
                &mut NullTurnSink
            )
            .await
            .unwrap(),
            LoopOutcome::Answered("done".into())
        );
        assert!(tools.calls.borrow().is_empty());
        let saved = sessions.inner.borrow();
        let saved = saved.as_ref().unwrap();
        let result = saved
            .conversation
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("preview"))
            .unwrap();
        assert_eq!(result.tool_ok, Some(true), "{}", result.text);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.text).unwrap()["actions"][0]["after_intent"],
            "requested change"
        );
        assert!(saved.permission_requests.is_empty());
    }
}

struct DisclosurePreviewTools {
    snapshot: crate::grant_disclosure::GrantDisclosureSnapshot,
    calls: Rc<RefCell<Vec<String>>>,
}

#[async_trait(?Send)]
impl ToolSeam for DisclosurePreviewTools {
    async fn current_grant_disclosure(
        &self,
    ) -> Result<Option<crate::grant_disclosure::GrantDisclosureSnapshot>, AgentError> {
        Ok(Some(self.snapshot.clone()))
    }
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError> {
        self.calls.borrow_mut().push(call.name.clone());
        unreachable!("desktop_preview_action must not dispatch to a device read seam")
    }
    async fn run_read_versioned(
        &self,
        call: &crate::resolved_call::ResolvedCall,
        _: &crate::seam::ExecContext,
        _: Option<&crate::action_version::ActionVersion>,
    ) -> crate::seam::ReadCompletion {
        self.calls.borrow_mut().push(call.name.clone());
        unreachable!("desktop_preview_action must not dispatch to a versioned read seam")
    }
    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        _: &crate::seam::ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        self.calls.borrow_mut().push(call.name.clone());
        unreachable!("desktop_preview_action must not dispatch to a mutating seam")
    }
}

#[tokio::test]
async fn pure_action_preview_skips_grant_disclosure_and_never_proposes_permission() {
    let (mut seed, providers, mut snapshot) = crate::grant_disclosure::tests::fixture();
    snapshot.grants.clear();
    let app = serde_json::json!({"token":"app","snapshot_id":"ui","object_kind":"application"});
    let target =
        serde_json::json!({"token":"button","snapshot_id":"ui","object_kind":"ui_element"});
    let node = |reference: serde_json::Value, role: &str| serde_json::json!({"object_ref":reference,"parent_index":null,"role":role,"name":"Allow","value":null,"is_protected":false,"enabled":"enabled","supported_actions":["invoke"],"location":{"status":"unavailable"}});
    seed.conversation = crate::result_model_ids::tests::evidence(
        "desktop_inspect_ui",
        "ui-read",
        serde_json::json!({"query":"Allow"}),
        serde_json::json!({"ReadContext":{"DesktopUiInspect":{"snapshot_id":"ui","application_token":"app","adapter":{"kind":"macos_accessibility","version":crate::ai_agent::MACOS_ACCESSIBILITY_ADAPTER_VERSION},"nodes":[node(app,"application"),node(target,"button")],"truncated":false}}}),
    );
    for message in &mut seed.conversation {
        if message.role == ChatRole::Assistant {
            message.replay_disposition = tool_meta().replay;
        } else if message.role == ChatRole::Tool {
            message.tool_ok = Some(true);
        }
        if let Some(label) = message.data_envelope.as_mut() {
            label.allowed_destinations = vec![
                desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                    connection_id: "gateway".into(),
                    connection_revision: 1,
                    model_id: "model".into(),
                    profile_revision: 1,
                },
            ];
        }
    }
    seed.ui_references.observe(&seed.conversation).unwrap();
    let scope = seed.scope_snapshot.clone();
    let sessions = MemSession::default();
    *sessions.inner.borrow_mut() = Some(seed);
    let mut preview = tool_use("preview", crate::tool_names::DESKTOP_PREVIEW_ACTION);
    preview.tool_calls[0].arguments_json = serde_json::json!({
        "risk": "medium",
        "reversible": false,
        "data_egress": false,
        "actions": [{
            "target_id": "e1",
            "action": {"adapter": "ui_in_application", "action": {"action": {"kind": "invoke"}}},
            "before_summary": "Dialog visible",
            "after_intent": "Click Allow",
            "verification": "Dialog closes"
        }]
    })
    .to_string();
    let model = SkillModel(ScriptModel {
        turns: RefCell::new([preview, answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    });
    let calls = Rc::new(RefCell::new(vec![]));
    let tools = DisclosurePreviewTools {
        snapshot,
        calls: calls.clone(),
    };
    let registry = crate::agent_policy::targetless_web_internal_tools();
    let clock = || "1970-01-01T00:00:00.500Z".to_string();
    let mut turn_deps = deps(&sessions, &model, &tools, &registry, &clock);
    turn_deps.provider_registry = Some(&providers);
    let mut params = claim();
    params.current_pdp_scope = scope;
    assert_eq!(
        run_agent_turn(
            &turn_deps,
            params,
            ChatMessage::text("user", ChatRole::User, "Click Allow"),
            &mut NullTurnSink,
        )
        .await
        .unwrap(),
        LoopOutcome::Answered("done".into())
    );
    assert!(calls.borrow().is_empty());
    let saved = sessions.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(saved.permission_requests.is_empty());
    let result = saved
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some("preview"))
        .unwrap();
    assert_eq!(result.tool_ok, Some(true), "{}", result.text);
}
