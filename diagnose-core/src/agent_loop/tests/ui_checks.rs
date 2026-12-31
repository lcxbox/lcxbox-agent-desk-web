use super::*;
use crate::session::{ActionIdentity, WorkKind};
use serde_json::json;

const UI: &str = "desktop_run_ui_actions";
const NOW: &str = "2026-06-20T00:00:09Z";

fn observed_session() -> PersistedAgentSession {
    observed_controls(true)
}

fn observed_controls(include_app: bool) -> PersistedAgentSession {
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, exec_scope(), NOW);
    let reference = |kind: &str, token: &str| {
        json!({
            "object_kind":kind,"token":token,"snapshot_id":"desktop"
        })
    };
    session.conversation.push(replayable_calls(
        "original",
        "",
        vec![ToolCallRef {
            id: "observe".into(),
            name: "desktop_inspect_ui".into(),
            arguments_json: r#"{"query":"Name"}"#.into(),
        }],
    ));
    session.conversation.push(ChatMessage::tool_result("observed","observe",json!({
        "ReadContext":{"DesktopUiInspect":{"application_token":"app","truncated":false,"nodes":[
            {"object_ref":reference("application","app"),"role":"application","name":"Form"},
            {"object_ref":reference("ui_element","field"),"role":"edit","enabled":"enabled","is_protected":false,"supported_actions":["set_value","toggle","select","focus"]},
            {"object_ref":reference("ui_element","button"),"role":"button","enabled":"enabled","is_protected":false,"supported_actions":["invoke"]},
            {"object_ref":reference("ui_element","date"),"role":"button","enabled":"enabled","is_protected":false,"supported_actions":["set_value"]},
            {"object_ref":reference("ui_element","alert"),"role":"button","enabled":"enabled","is_protected":false,"supported_actions":["toggle"]}
        ]}}
    }).to_string()));
    if !include_app {
        let message = &mut session.conversation[1];
        let mut body: serde_json::Value = serde_json::from_str(&message.text).unwrap();
        body["ReadContext"]["DesktopUiInspect"]["nodes"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        message.text = body.to_string();
    }
    session
        .ui_references
        .observe(&session.conversation)
        .unwrap();
    session
}

fn write(id: &str, element: &str, action: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: UI.into(),
        arguments_json: json!({"steps":[{"element_id":element,"action":action}]}).to_string(),
    }
}

#[test]
fn controls_bind_to_the_observed_owner_without_an_application_alias() {
    let session = observed_controls(false);
    let resolve = |call: &ToolCall| {
        crate::ui_model_ids::resolve_session_call_with_context(call, &session, 0, None)
    };
    let mut call = write("click", "e2", json!({"kind":"invoke"}));
    let native = resolve(&call).unwrap();
    assert!(native.arguments_json.contains("button"));
    assert!(native.arguments_json.contains(r#""token":"app""#));
    for supplied in ["app", "a1", "w1", "e2"] {
        let mut value: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
        value["application_id"] = json!(supplied);
        assert!(
            resolve(&ToolCall {
                arguments_json: value.to_string(),
                ..call.clone()
            })
            .is_err()
        );
    }
    call.arguments_json = call.arguments_json.replace("e2", "w1");
    assert!(resolve(&call).is_err());
}

#[tokio::test]
async fn incomplete_inspection_and_foreground_command_never_reach_the_device() {
    for (name, args, guidance) in [
        ("desktop_inspect_ui", r#"{"max_depth":10}"#, "root_id"),
        ("command_run", r#"{"command":"pwd"}"#, "timeout_ms"),
    ] {
        let tool = crate::ai_agent::ai_agent_provider_registry_ref()
            .registered_tools()
            .into_iter()
            .find(|t| t.name() == name)
            .unwrap();
        let mut params = exec_claim();
        if let Some(capability) = tool.required_device_capability {
            params.current_pdp_scope.granted.push(capability);
        }
        let mut seed = observed_session();
        seed.surface = crate::session::AgentSessionSurface::AiAgent;
        seed.input_revision = 1;
        seed.latest_input_seq = 1;
        seed.scope_snapshot = params.current_pdp_scope.clone();
        let store = MemSession {
            inner: RefCell::new(Some(seed)),
            ..Default::default()
        };
        let model = ScriptModel {
            turns: RefCell::new([tool_use_args("bad", name, args), answer("correct input")].into()),
            requests: Default::default(),
        };
        let runtime = tools(vec![]);
        let outcome = run_agent_turn(
            &exec_deps(&store, &model, &runtime, &[tool], &|| NOW.into()),
            params,
            ChatMessage::text("u", ChatRole::User, "Check the request"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(outcome, LoopOutcome::Answered("correct input".into()));
        assert!(runtime.exec_calls.borrow().is_empty() && runtime.reads.borrow().is_empty());
        let requests = model.requests.borrow();
        assert_eq!(requests.len(), 2);
        let error = requests[1]
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("bad"))
            .unwrap();
        assert_eq!(error.tool_ok, Some(false));
        assert!(error.text.contains(guidance), "{}", error.text);
    }
}

#[tokio::test]
async fn a_single_observation_resolves_repeated_keypad_presses_in_order() {
    let mut session = observed_controls(false);
    session.surface = crate::session::AgentSessionSurface::AiAgent;
    session.input_revision = 1;
    session.latest_input_seq = 1;
    let keys = ["AC", "2", "5", "6", "×", "4", "÷", "7", "="];
    let mut nodes: Vec<_> = keys
        .iter()
        .map(|key| {
            json!({
                "object_ref":{"object_kind":"ui_element","token":key,"snapshot_id":"desktop"},
                "role":"button","name":key,"enabled":"enabled","is_protected":false,
                "supported_actions":["invoke"]
            })
        })
        .collect();
    let display = |token: &str, expr: &str, value: &str| {
        vec![
            json!({"object_ref":{"object_kind":"window","token":"main","snapshot_id":"desktop"},"role":"AXWindow","name":"Calculator"}),
            json!({"object_ref":{"object_kind":"ui_element","token":token,"snapshot_id":"desktop"},"role":"AXScrollArea","name":"Result","parent_index":0}),
            json!({"role":"AXStaticText","object_ref":{"object_kind":"ui_element","token":format!("{token}-expression"),"snapshot_id":"desktop"},"is_protected":false,"enabled":"enabled","value":expr,"parent_index":1}),
            json!({"role":"AXStaticText","object_ref":{"object_kind":"ui_element","token":format!("{token}-value"),"snapshot_id":"desktop"},"is_protected":false,"enabled":"enabled","value":value,"parent_index":1}),
        ]
    };
    let mut initial = display("old", "2+3", "5");
    nodes.insert(0, initial.remove(0));
    initial[1]["parent_index"] = json!(nodes.len());
    initial[2]["parent_index"] = json!(nodes.len());
    nodes.extend(initial);
    session.conversation[1].text = json!({"ReadContext":{"DesktopUiInspect":{
        "application_token":"calculator","truncated":false,"nodes":nodes
    }}})
    .to_string();
    session.ui_references = Default::default();
    session
        .ui_references
        .observe(&session.conversation)
        .unwrap();
    let sequence = [1, 2, 3, 4, 3, 5, 3, 6, 4, 7, 4, 8, 9];
    let batch = |n: usize| ToolCall {
        id: "keypad".into(),
        name: UI.into(),
        arguments_json: json!({"steps":sequence.iter().cycle().take(n).map(|id|
            json!({"element_id":format!("e{id}"),"action":{"kind":"invoke"}})
        ).collect::<Vec<_>>()})
        .to_string(),
    };
    let resolve =
        |n| crate::ui_model_ids::resolve_session_call_with_context(&batch(n), &session, 0, None);
    let call = resolve(13).unwrap();
    let input: serde_json::Value = serde_json::from_str(&call.arguments_json).unwrap();
    assert_eq!(input["application"]["token"], "calculator");
    let actual: Vec<_> = std::iter::once(&input)
        .chain(input["remaining_steps"].as_array().unwrap())
        .map(|step| step["target"]["token"].as_str().unwrap())
        .collect();
    assert_eq!(
        actual,
        [
            "AC", "2", "5", "6", "5", "×", "5", "4", "6", "÷", "6", "7", "="
        ]
    );
    assert!(resolve(20).is_ok());
    assert!(resolve(21).is_err());

    let session = MemSession {
        inner: RefCell::new(Some(session)),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args("keypad", UI, &batch(13).arguments_json),
                tool_use_args("readback", "desktop_inspect_ui", r#"{"root_id":"w1"}"#),
                answer("checked"),
            ]
            .into(),
        ),
        requests: Default::default(),
    };
    let mut receipt = success(json!([]));
    receipt["completed_steps"] = json!(13);
    let mut scripted = tools(vec![completed("keypad", receipt, false)]);
    scripted.ui_observation = Some(json!({"ReadContext":{"DesktopUiInspect":{
        "application_token":"calculator","adapter":{"kind":"macos_accessibility","version":"1"},"snapshot_id":"desktop","truncated":false,"nodes":display("new","2565×546÷67","20902.8358209")
    }}}));
    let registry = vec![
        mutating_tool(UI, Capability::CommandRunConfirmed),
        read_tool("desktop_inspect_ui", Capability::SystemReadInfo),
    ];
    run_agent_turn(
        &exec_deps(&session, &model, &scripted, &registry, &|| NOW.into()),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "Evaluate on the keypad"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(scripted.exec_calls.borrow().as_slice(), ["keypad"]);
    assert_eq!(scripted.reads.borrow().as_slice(), ["desktop_inspect_ui"]);
    let requests = model.requests.borrow();
    assert_eq!(requests.len(), 3);
    let after_write = crate::ui_model_ids::project_request(&requests[1]);
    let receipt = &after_write
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("keypad"))
        .unwrap()
        .text;
    let receipt: serde_json::Value = serde_json::from_str(receipt).unwrap();
    assert_eq!(receipt["completed_steps"], 13);
    assert_eq!(receipt["verification_status"], "unverified");
    assert_eq!(receipt["host_call"]["status"], "unverified");
    assert!(
        receipt["host_call"]["guidance"]
            .as_str()
            .unwrap()
            .contains("full expression")
    );
    let after_read = crate::ui_model_ids::project_request(&requests[2]);
    let text = &after_read
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("readback"))
        .unwrap()
        .text;
    assert!(
        text.contains("2565×546÷67") && text.contains("20902.8358209"),
        "{text}"
    );
    assert!(!text.contains("2+3"));
}

#[test]
fn window_input_uses_only_the_observed_window_and_checks_every_step() {
    let mut session = observed_controls(false);
    let msg = &mut session.conversation[1];
    let mut body: serde_json::Value = serde_json::from_str(&msg.text).unwrap();
    let window = |id: &str| json!({"token":id,"snapshot_id":"desktop","object_kind":"window"});
    let ui = &mut body["ReadContext"]["DesktopUiInspect"];
    ui["nodes"][1]["location"] = json!({"window":window("window")});
    ui["owner_selectable_windows"] =
        json!([{"object_ref":window("window")},{"object_ref":window("other")}]);
    msg.text = body.to_string();
    session.ui_references = Default::default();
    session
        .ui_references
        .observe(&session.conversation)
        .unwrap();
    let resolve = |id: &str, steps: serde_json::Value| {
        let call = ToolCall {
            id: "input".into(),
            name: "desktop_send_background_input".into(),
            arguments_json: json!({"window_id":id,"steps":steps}).to_string(),
        };
        crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 0, None)
    };
    let steps = json!([{"kind":"type_text","text":"2"},{"kind":"click","element_id":"e2"}]);
    let native = resolve("w1", steps.clone()).unwrap();
    assert_eq!(crate::application_batch::actions(&native).unwrap().len(), 2);
    assert!(resolve("w2", steps).is_err());
    let missing = resolve(
        "w1",
        json!([{"kind":"type_text","text":"2"},{"kind":"click","position":{"x":3,"y":2}}]),
    )
    .unwrap_err();
    assert!(missing.message.contains("screenshot"));
}

#[test]
fn recorded_application_alias_replays_only_in_history() {
    let session = observed_session();
    let call = write("invoke", "e2", json!({"kind":"invoke"}));
    let legacy = ToolCall {
        arguments_json:
            json!({"application_id":"a1","steps":[{"element_id":"e2","action":{"kind":"invoke"}}]})
                .to_string(),
        ..call.clone()
    };
    let resolved =
        crate::ui_model_ids::resolve_session_call_with_context(&call, &session, 0, None).unwrap();
    assert_eq!(
        resolved,
        crate::ui_model_ids::resolve_recorded_call(&legacy, &session).unwrap()
    );
    assert_eq!(
        resolved,
        crate::ui_model_ids::resolve_recorded_call(&call, &session).unwrap()
    );
    assert!(
        crate::ui_model_ids::resolve_session_call_with_context(&legacy, &session, 0, None).is_err()
    );
}

fn completed(id: &str, body: serde_json::Value, failed: bool) -> ExecOutcome {
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Json,
        content: body.to_string(),
        image_data_url: None,
        document_preview: None,
    };
    let label = crate::action_result::ActionResultOrigin {
        command_completion: None,
        schema_version: 1,
        turn_fence: crate::action_turn_fence::AgentTurnFence {
            desktop: None,
            schema_version: 1,
            control_revision: 1,
            conversation_id: "conv".into(),
            turn_id: "turn-1".into(),
            actor_id: "actor".into(),
            device_id: "device".into(),
            input_revision: 1,
            lease_token: 1,
        },
        tool_call_id: id.into(),
        provider_id: "desktop.ui_action".into(),
        tool_name: UI.into(),
        source_object_id: format!("device:{id}"),
        source_envelope_ids: vec!["original-input".into()],
        sensitivity: Sensitivity::Sensitive,
        retention: RetentionBoundary {
            expires_at_unix_ms: None,
            delete_with_run: true,
        },
        ephemeral: false,
    }
    .receipt(
        ActionIdentity::new(42, id, format!("generation-{id}"), WorkKind::ComputerAction),
        1,
        1000,
        &output,
    )
    .unwrap()
    .envelope;
    let event_id = Some(format!("completed-{id}"));
    let data_envelope = Some(label);
    if failed {
        ExecOutcome::Failed {
            output,
            event_id,
            data_envelope,
        }
    } else {
        ExecOutcome::Executed {
            output,
            event_id,
            data_envelope,
        }
    }
}

fn success(checks: serde_json::Value) -> serde_json::Value {
    json!({"status":"completed","execution_status":"dispatch_completed","verification_status":"unverified","completed_steps":1,"checks":checks})
}

#[tokio::test]
async fn accepted_checks_gate_only_the_issuing_groups_writes_and_reach_the_next_model_request() {
    for state in ["matched", "unavailable", "mismatched", "pending", "unknown"] {
        let initial = observed_session();
        let first = write(
            "c1",
            "e1",
            json!({"kind":"set_value","params":{"value":"new"}}),
        );
        let save = write("save", "e2", json!({"kind":"invoke"}));
        for (call, expected) in [(&first, true), (&save, false)] {
            let resolved =
                crate::ui_model_ids::resolve_session_call_with_context(call, &initial, 1, None)
                    .unwrap();
            assert_eq!(pending_ui_check(&resolved), expected);
        }
        let session = MemSession {
            inner: RefCell::new(Some(initial)),
            ..Default::default()
        };
        let mut turn = tool_use("reading", "read_sys");
        turn.tool_calls.insert(0, first);
        turn.tool_calls.push(save.clone());
        let mut turns = std::collections::VecDeque::from([turn]);
        let action = ActionIdentity::new(42, "request", "generation", WorkKind::ComputerAction);
        let mut results = vec![match state {
            "pending" => ExecOutcome::Dispatched(action),
            "unknown" => ExecOutcome::Unknown(action),
            "mismatched" => completed(
                "c1",
                json!({
                    "status":"stopped_on_error","phase":"verification","effect":"may_have_effect",
                    "completed_steps":0,"failed_step_number":1,"checks":[{"step":1,"state":state}],
                    "error":{"message":"Step 1 was submitted. The observed state differed."}
                }),
                true,
            ),
            _ => completed("c1", success(json!([{"step":1,"state":state}])), false),
        }];
        if state == "matched" {
            results.push(completed("save", success(json!([])), false));
        } else if state == "unavailable" {
            // A fresh model decision can choose the next authorized operation.
            turns.push_back(tool_use_args("replanned", UI, &save.arguments_json));
            results.push(completed("replanned", success(json!([])), false));
        }
        turns.push_back(answer("reviewed"));
        let model = ScriptModel {
            turns: RefCell::new(turns),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let scripted = tools(results);
        let registry = vec![
            mutating_tool(UI, Capability::CommandRunConfirmed),
            read_tool("read_sys", Capability::SystemReadInfo),
        ];
        let result = run_agent_turn(
            &exec_deps(&session, &model, &scripted, &registry, &|| NOW.into()),
            exec_claim(),
            ChatMessage::text("u", ChatRole::User, "Fill the form"),
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(result, LoopOutcome::Answered("reviewed".into()));
        let calls = scripted.exec_calls.borrow();
        match state {
            "matched" => assert_eq!(calls.as_slice(), ["c1", "save"]),
            "unavailable" => assert_eq!(calls.as_slice(), ["c1", "replanned"]),
            _ => assert_eq!(calls.as_slice(), ["c1"]),
        }
        if state == "mismatched" {
            assert!(scripted.reads.borrow().is_empty());
        } else {
            assert_eq!(scripted.reads.borrow().as_slice(), ["read_sys"]);
        }
        let requests = model.requests.borrow();
        assert_eq!(requests.len(), if state == "unavailable" { 3 } else { 2 });
        let projected = crate::ui_model_ids::project_request(&requests[1]);
        let messages = &projected.messages;
        for id in ["c1", "reading", "save"] {
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| m.tool_call_id.as_deref() == Some(id))
                    .count(),
                1,
                "{state} {id}"
            );
        }
        let message = messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c1"))
            .unwrap();
        match state {
            "matched" => {
                assert!(
                    message.text.contains("Skip redundant reads"),
                    "{}",
                    message.text
                );
                assert!(!message.text.contains("Verify the outcome independently"));
            }
            "unavailable" | "mismatched" => {
                assert!(
                    message.text.contains("Step 1 was submitted"),
                    "{}",
                    message.text
                );
                assert!(
                    message.text.contains("element_only=true"),
                    "{}",
                    message.text
                );
            }
            _ => assert!(!message.text.contains("Skip redundant reads")),
        }
        let stored = session.inner.borrow();
        let saved = stored.as_ref().unwrap();
        let message = saved
            .conversation
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c1"))
            .unwrap();
        assert!(!message.text.contains("host_call"));
        if matches!(state, "unavailable" | "pending" | "unknown") {
            let deferred = saved
                .conversation
                .iter()
                .find(|m| m.tool_call_id.as_deref() == Some("save"))
                .unwrap();
            assert_eq!(deferred.tool_status, Some(ToolStatus::NotExecuted));
            assert!(deferred.text.contains(WRITE_DEFERRED));
        }
    }
}

#[test]
fn failed_keypad_press_requires_prefix_reconciliation_without_replaying_the_batch() {
    let failure = json!({
        "status":"stopped_on_error","phase":"execution","completed_steps":4,
        "failed_step_number":5,"effect":"no_effect","checks":[],
        "error":{"kind":"invalid_input","message":"element no longer available"}
    });
    let ExecOutcome::Failed {
        output,
        data_envelope,
        ..
    } = completed("keys", failure, true)
    else {
        unreachable!()
    };
    for status in [ToolStatus::Partial, ToolStatus::Unknown] {
        let mut message =
            ChatMessage::tool_result("done", "keys", &output.content).with_tool_status(status);
        message.set_label(data_envelope.clone());
        crate::ui_model_ids::project_call_facts(&mut message);
        let body: serde_json::Value = serde_json::from_str(&message.text).unwrap();
        assert_eq!(body["completed_steps"], 4);
        assert_eq!(body["failed_step_number"], 5);
        let guidance = body["host_call"]["guidance"].as_str().unwrap();
        if status == ToolStatus::Partial {
            assert!(guidance.contains("visible prefix") && guidance.contains("stop and report"));
            assert!(guidance.contains("Never replay"));
        } else {
            assert!(guidance.contains("Do not retry"));
        }
    }
}

#[test]
fn late_checks_do_not_restore_redacted_or_unrelated_results() {
    let ExecOutcome::Executed {
        output,
        data_envelope: Some(label),
        ..
    } = completed(
        "c1",
        success(json!([{"step":1,"state":"already_satisfied"}])),
        false,
    )
    else {
        unreachable!()
    };
    let mut late = ChatMessage::untrusted_output("done", "c1", "task", &output.content)
        .with_tool_status(ToolStatus::Unverified);
    late.set_label(Some(label));
    let mut copy = late.clone();
    crate::ui_model_ids::project_call_facts(&mut copy);
    assert!(
        copy.text
            .contains("Already satisfied without changing the control")
    );
    assert_eq!(late.text, output.content);
    for mismatch in [
        "unrelated",
        "different-call",
        "placeholder",
        "redacted",
        "untrusted",
    ] {
        let mut copy = late.clone();
        match mismatch {
            "unrelated" => {
                copy.data_envelope
                    .as_mut()
                    .unwrap()
                    .provenance
                    .source_tool_name = "desktop_send_background_input".into()
            }
            "different-call" => copy.tool_call_id = Some("wait".into()),
            "placeholder" => copy.text = "[historical reference]".into(),
            "redacted" => copy.text = copy.text.replace("already_satisfied", "<redacted>"),
            _ => copy.data_envelope.as_mut().unwrap().envelope_id = "unverified-result-1".into(),
        }
        crate::ui_model_ids::project_call_facts(&mut copy);
        assert!(
            !copy
                .text
                .contains("Already satisfied without changing the control")
        );
        assert!(copy.text.contains("Verify the outcome independently"));
    }
}

#[tokio::test]
async fn resuming_a_read_after_an_unconfirmed_write_never_runs_a_preapproved_save() {
    use crate::dynamic_run::{
        PermissionDecisionActor, PermissionDecisionProjection, PermissionItemDisposition,
    };
    use crate::session::{PreRequested, PriorUiWriteState, PriorUiWriteTarget};
    let mut session = observed_session();
    let field = write(
        "c1",
        "e1",
        json!({"kind":"toggle","params":{"desired":true}}),
    );
    let save = write("save", "e2", json!({"kind":"invoke"}));
    let read = ToolCall {
        id: "reading".into(),
        name: "read_sys".into(),
        arguments_json: "{}".into(),
    };
    session.conversation.push(replayable_calls(
        "issuing",
        "",
        vec![field.to_ref(), read.to_ref(), save.to_ref()],
    ));
    session.conversation.push(
        ChatMessage::tool_result(
            "done",
            "c1",
            success(json!([{"step":1,"state":"unavailable"}])).to_string(),
        )
        .with_tool_status(ToolStatus::Unverified),
    );
    let mut waiting = permission_proposal::step_marker(
        &session,
        "reading",
        "read-grant",
        "issuing",
        &[save],
        &[PriorUiWriteState {
            call_id: "c1".into(),
            target: PriorUiWriteTarget::Resolved("device".into()),
            executed: true,
            paused_for_permission: false,
            needs_replan: true,
        }],
    );
    waiting.pre_requested.push(PreRequested {
        call_id: "save".into(),
        request_id: "save-grant".into(),
    });
    session.pause_for_permission(waiting);
    let mut session: PersistedAgentSession =
        serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
    for (request, call) in [("read-grant", "reading"), ("save-grant", "save")] {
        session
            .permission_decisions
            .push(PermissionDecisionProjection {
                request_id: request.into(),
                input_revision: session.input_revision,
                actor: PermissionDecisionActor::Owner,
                items: vec![PermissionItemDisposition {
                    review_limited: false,
                    denial: None,
                    item_id: call.into(),
                    approved: true,
                    actor: PermissionDecisionActor::Owner,
                    reason_code: None,
                }],
            });
    }
    assert!(session.release_awaiting_permission("read-grant").unwrap().0);
    let store = MemSession {
        inner: RefCell::new(Some(session)),
        ..Default::default()
    };
    let model = ScriptModel {
        turns: RefCell::new([answer("reviewed")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    let registry = vec![
        mutating_tool(UI, Capability::CommandRunConfirmed),
        read_tool("read_sys", Capability::SystemReadInfo),
    ];
    let result = resume_agent_turn(
        &exec_deps(&store, &model, &scripted, &registry, &|| NOW.into()),
        ClaimTurnParams {
            trigger_origin: TriggerOrigin::PermissionDecision,
            ..exec_claim()
        },
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(result, LoopOutcome::Answered("reviewed".into()));
    assert_eq!(scripted.reads.borrow().as_slice(), ["read_sys"]);
    assert!(scripted.exec_calls.borrow().is_empty());
    let saved = store.inner.borrow();
    let messages = &saved.as_ref().unwrap().conversation;
    for (id, state) in [
        ("c1", ToolStatus::Unverified),
        ("reading", ToolStatus::Completed),
        ("save", ToolStatus::NotExecuted),
    ] {
        let mut results = messages
            .iter()
            .filter(|m| m.tool_call_id.as_deref() == Some(id));
        let one = results.next().unwrap();
        assert_eq!(one.tool_status, Some(state), "{}", one.text);
        if id == "save" {
            assert!(one.text.contains(WRITE_DEFERRED));
        }
        assert!(results.next().is_none());
    }
}

#[tokio::test]
async fn a_three_field_batch_needs_no_separate_read_or_extra_model_round() {
    let session = MemSession {
        inner: RefCell::new(Some(observed_session())),
        ..Default::default()
    };
    let turn = tool_use_args(
        "fields",
        UI,
        &json!({
            "steps":[
                {"element_id":"e1","action":{"kind":"set_value","params":{"value":"Review"}}},
                {"element_id":"e3","action":{"kind":"set_value","params":{"value":"15:00"}}},
                {"element_id":"e4","action":{"kind":"toggle","params":{"desired":true}}}
            ]
        })
        .to_string(),
    );
    let model = ScriptModel {
        turns: RefCell::new([turn, answer("Fields checked")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let mut receipt = success(json!([
        {"step":1,"state":"matched"},
        {"step":2,"state":"matched"},
        {"step":3,"state":"already_satisfied"}
    ]));
    receipt["completed_steps"] = json!(3);
    let scripted = tools(vec![completed("fields", receipt.clone(), false)]);
    let registry = vec![mutating_tool(UI, Capability::CommandRunConfirmed)];
    run_agent_turn(
        &exec_deps(&session, &model, &scripted, &registry, &|| NOW.into()),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "Fill three fields"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(scripted.exec_calls.borrow().as_slice(), ["fields"]);
    assert!(scripted.reads.borrow().is_empty());
    let requests = model.requests.borrow();
    assert_eq!(requests.len(), 2);
    let next = crate::ui_model_ids::project_request(&requests[1]);
    let output = next
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("fields"))
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&output.text).unwrap();
    assert_eq!(body["checks"], receipt["checks"]);
    let guidance = body["host_call"]["guidance"].as_str().unwrap();
    assert!(guidance.contains("1, 2"));
    assert!(guidance.contains("Already satisfied without changing the control"));
    assert!(guidance.contains("saving require separate evidence"));
}

#[tokio::test]
async fn unsupported_second_step_runs_nothing_and_only_repeats_visible_actions() {
    for visible in [false, true] {
        let mut initial = observed_session();
        let history = &mut initial.conversation;
        let mut source = crate::result_model_ids::test_fixtures::evidence(
            "desktop_inspect_ui",
            "observe",
            json!({"query":"Name"}),
            serde_json::from_str(&history[1].text).unwrap(),
        );
        let user = source.remove(0);
        let policy = crate::model_egress::ModelEgressPolicy {
            destination: user.data_envelope.as_ref().unwrap().allowed_destinations[0].clone(),
            selected_source_tools: Default::default(),
            export_authorization_id: "request".into(),
            now_unix_ms: 1,
            byte_cap: 65536,
            permission_resume: false,
        };
        if visible {
            history[0].data_envelope = user.data_envelope.clone();
        }
        history[1].tool_status = Some(ToolStatus::Completed);
        history[1].tool_ok = Some(true);
        let mut label = source.pop().unwrap().data_envelope.unwrap();
        label.allowed_destinations.clear();
        history[1].data_envelope = Some(label);
        let mut turn = tool_use_args(
            "invalid-step",
            UI,
            &json!({
                "steps":[
                    {"element_id":"e1","action":{"kind":"set_value","params":{"value":"private-value"}}},
                    {"element_id":"e2","action":{"kind":"select"}}
                ]
            }).to_string(),
        );
        turn.provider_meta.data_envelope = Some(
            policy
                .derive_model_output_envelope(
                    &turn,
                    std::slice::from_ref(user.data_envelope.as_ref().unwrap()),
                )
                .unwrap(),
        );
        let session = MemSession {
            inner: RefCell::new(Some(initial)),
            ..Default::default()
        };
        let model = ScriptModel {
            turns: RefCell::new([turn, answer("reviewed")].into()),
            requests: Rc::default(),
        };
        let scripted = tools(vec![]);
        let registry = vec![mutating_tool(UI, Capability::CommandRunConfirmed)];
        let result = run_agent_turn(
            &exec_deps(&session, &model, &scripted, &registry, &|| NOW.into()),
            exec_claim(),
            user,
            &mut NullTurnSink,
        )
        .await
        .unwrap();
        assert_eq!(result, LoopOutcome::Answered("reviewed".into()));
        assert!(scripted.exec_calls.borrow().is_empty());
        let projected = crate::ui_model_ids::project_request(&model.requests.borrow()[1]);
        let message = projected
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("invalid-step"))
            .unwrap();
        assert_eq!(message.tool_status, Some(ToolStatus::InvalidInput));
        assert!(
            message
                .text
                .contains("Step 2: Control does not support select"),
            "{}",
            message.text
        );
        assert!(message.text.contains("No steps ran"));
        assert!(!message.text.contains("private-value"));
        assert_eq!(
            message.text.contains("Observed actions: invoke."),
            visible,
            "{}",
            message.text
        );
    }
}
