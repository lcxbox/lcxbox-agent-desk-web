use super::*;

fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: name.into(),
        arguments_json: arguments.to_string(),
    }
}

fn parse(name: &str, arguments: serde_json::Value) -> Result<Operation, AgentError> {
    parse_arguments(&call(name, arguments), &[])
}

#[test]
fn every_registered_tool_has_an_effect_and_an_object_schema() {
    let tools = registry();
    let names: std::collections::BTreeSet<_> = tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(names.len(), tools.len());
    for tool in &tools {
        assert_eq!(effect(tool.name()), Some(tool.effect));
        assert_eq!(tool.spec.parameters_schema["type"], "object");
        assert_eq!(tool.spec.parameters_schema["additionalProperties"], false);
    }
    // Only the subagent reports; only the main agent plans and controls.
    for name in [
        crate::tool_names::SUBAGENT_REPORT,
        crate::tool_names::SUBAGENT_REPORT,
        crate::tool_names::SUBAGENT_LIST_MY_TASKS,
        crate::tool_names::SUBAGENT_WAIT_DEVICE,
    ] {
        assert_eq!(effect(name), Some(ToolEffect::SubAgentReport), "{name}");
    }
    assert_eq!(
        effect(crate::tool_names::SUBAGENT_MANAGE),
        Some(ToolEffect::SubAgentControl)
    );
    assert_eq!(
        effect(crate::tool_names::SUBAGENT_MANAGE_TASK),
        Some(ToolEffect::SubAgentControl)
    );
    assert_eq!(
        effect(crate::tool_names::SUBAGENT_MANAGE_TASK),
        Some(ToolEffect::SubAgentControl)
    );
    assert_eq!(effect("send_subagent_request"), None);
}

#[test]
fn creation_follows_all_main_devices_unless_a_subset_is_given() {
    let Operation::Create(request) = parse(
        crate::tool_names::SUBAGENT_MANAGE,
        json!({"operation":"create","name":"Disk checker","instructions":"Check disks"}),
    )
    .unwrap() else {
        panic!("create")
    };
    assert_eq!(request.devices, DeviceSelection::FollowMain);
    let Operation::Create(request) = parse(
        crate::tool_names::SUBAGENT_MANAGE,
        json!({"operation":"create","name":"Disk checker","instructions":"Check disks","device_refs":["d1"]}),
    )
    .unwrap() else {
        panic!("create")
    };
    assert_eq!(request.devices, DeviceSelection::Subset(vec!["d1".into()]));
    for invalid in [
        json!({"operation":"create","name":" ","instructions":"x"}),
        json!({"operation":"create","name":"a\nb","instructions":"x"}),
        json!({"operation":"create","name":"a","instructions":"x","device_refs":[]}),
        json!({"operation":"create","name":"a","instructions":"x","device_refs":["d1","d1"]}),
        json!({"operation":"create","name":"a","instructions":"x","extra":true}),
    ] {
        assert!(
            parse(crate::tool_names::SUBAGENT_MANAGE, invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn an_update_changes_something_and_chooses_one_device_mode() {
    assert!(matches!(
        parse(
            crate::tool_names::SUBAGENT_MANAGE,
            json!({"operation":"update","subagent_id":"s","expected_version":1,"follow_all_devices":true})
        ),
        Ok(Operation::Update(UpdateRequest {
            devices: Some(DeviceSelection::FollowMain),
            ..
        }))
    ));
    for invalid in [
        json!({"operation":"update","subagent_id":"s","expected_version":1}),
        json!({"operation":"update","subagent_id":"s","expected_version":0,"name":"x"}),
        json!({"operation":"update","subagent_id":"s","expected_version":1,"device_refs":["d"],"follow_all_devices":true}),
    ] {
        assert!(
            parse(crate::tool_names::SUBAGENT_MANAGE, invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn assignment_defaults_details_and_criteria() {
    let Operation::Assign(request) = parse(
        crate::tool_names::SUBAGENT_MANAGE_TASK,
        json!({"operation":"assign","subagent_id":"s","title":"Check /var"}),
    )
    .unwrap() else {
        panic!("assign")
    };
    assert_eq!(request.details, "");
    assert!(request.acceptance_criteria.is_empty());
    assert!(
        parse(
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation":"assign","subagent_id":"s","title":" "})
        )
        .is_err()
    );
}

#[test]
fn a_subagent_records_only_its_own_states_and_ends_with_a_summary() {
    let update = |state: &str, summary: Option<&str>| {
        let mut arguments =
            json!({"operation":"update_task","task_id":"t","state":state,"expected_revision":1});
        if let Some(summary) = summary {
            arguments["summary"] = summary.into();
        }
        parse(crate::tool_names::SUBAGENT_REPORT, arguments)
    };
    assert!(update("in_progress", None).is_ok());
    assert!(update("blocked", Some("Waiting for the device")).is_ok());
    assert!(update("done", Some("91% used")).is_ok());
    assert!(update("done", None).is_err());
    assert!(update("unable", None).is_err());
    assert!(update("cancelled", Some("x")).is_err());
    assert!(update("todo", None).is_err());
    assert!(
        parse(
            crate::tool_names::SUBAGENT_REPORT,
            json!({"operation":"update_task","task_id":"t","state":"in_progress","expected_revision":1,"evidence_refs":["r1"]})
        )
        .is_err()
    );
}

#[test]
fn task_pages_are_bounded_and_my_tasks_name_no_subagent() {
    let Operation::ListTasks(query) = parse(
        crate::tool_names::SUBAGENT_LIST,
        json!({"target":"tasks","states":["todo","done"]}),
    )
    .unwrap() else {
        panic!("tasks")
    };
    assert_eq!(query.limit, 20);
    assert_eq!(
        query.states,
        [SubAgentTaskState::Todo, SubAgentTaskState::Done]
    );
    assert!(
        parse(
            crate::tool_names::SUBAGENT_LIST,
            json!({"target":"tasks","limit":0})
        )
        .is_err()
    );
    assert!(
        parse(
            crate::tool_names::SUBAGENT_LIST,
            json!({"target":"tasks","limit":MAX_TASK_PAGE + 1})
        )
        .is_err()
    );
    assert!(
        parse(
            crate::tool_names::SUBAGENT_LIST,
            json!({"target":"tasks","states":["done","done"]})
        )
        .is_err()
    );
    assert!(matches!(
        parse(crate::tool_names::SUBAGENT_LIST, json!({"target":"agents"})),
        Ok(Operation::List { subagent_id: None })
    ));
    assert!(matches!(
        parse(
            crate::tool_names::SUBAGENT_LIST,
            json!({"target":"agents","subagent_id":"sub-1"})
        ),
        Ok(Operation::List { subagent_id: Some(ref id) }) if id == "sub-1"
    ));
    assert!(
        parse(
            crate::tool_names::SUBAGENT_LIST,
            json!({"target":"agents","subagent_id":"bad id"})
        )
        .is_err()
    );
    for forbidden in [
        json!({"target":"agents","states":["todo"]}),
        json!({"target":"agents","cursor":"c1"}),
        json!({"target":"agents","limit":1}),
    ] {
        assert!(parse(crate::tool_names::SUBAGENT_LIST, forbidden).is_err());
    }
    assert!(matches!(
        parse(crate::tool_names::SUBAGENT_LIST_MY_TASKS, json!({})),
        Ok(Operation::ListMyTasks(_))
    ));
    assert!(
        parse(
            crate::tool_names::SUBAGENT_LIST_MY_TASKS,
            json!({"subagent_id":"s"})
        )
        .is_err()
    );
}

#[test]
fn messages_and_waits_are_bounded() {
    assert!(
        parse(
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation":"message","subagent_id":"s","text":"hi"})
        )
        .is_ok()
    );
    assert!(
        parse(
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            json!({"operation":"message","subagent_id":"s","text":" "})
        )
        .is_err()
    );
    assert!(
        parse(
            crate::tool_names::SUBAGENT_REPORT,
            json!({"operation":"message_main","text":"x".repeat(MAX_MESSAGE_CHARS + 1)})
        )
        .is_err()
    );
    assert!(matches!(
        parse(crate::tool_names::SUBAGENT_WAIT, json!({})),
        Ok(Operation::WaitUpdates { task_ids }) if task_ids.is_empty()
    ));
    assert!(
        parse(
            crate::tool_names::SUBAGENT_WAIT,
            json!({"task_ids":["t","t"]})
        )
        .is_err()
    );
    let exact_wait: Vec<String> = (0..MAX_WAIT_TASKS).map(|i| format!("t{i}")).collect();
    assert_eq!(MAX_WAIT_TASKS, 64);
    assert!(matches!(
        parse(
            crate::tool_names::SUBAGENT_WAIT,
            json!({"task_ids": exact_wait})
        ),
        Ok(Operation::WaitUpdates { task_ids }) if task_ids.len() == MAX_WAIT_TASKS
    ));
    let mut too_many_wait = exact_wait;
    too_many_wait.push("overflow".into());
    assert!(
        parse(
            crate::tool_names::SUBAGENT_WAIT,
            json!({"task_ids": too_many_wait})
        )
        .is_err()
    );
    assert!(Operation::WaitUpdates { task_ids: vec![] }.requires_single_call());
    assert!(!Operation::List { subagent_id: None }.requires_single_call());
}

#[test]
fn defaults_match_without_accepting_changed_or_unknown_arguments() {
    let original = r#"{"subagent_id":"s","title":"Check"}"#;
    assert!(same_arguments(
        &Default::default(),
        crate::tool_names::SUBAGENT_MANAGE_TASK,
        original,
        r#"{"subagent_id":"s","title":"Check","details":"","acceptance_criteria":[]}"#
    ));
    for changed in [
        r#"{"subagent_id":"s","title":"Other"}"#,
        r#"{"subagent_id":"s","title":"Check","extra":false}"#,
    ] {
        assert!(!same_arguments(
            &Default::default(),
            crate::tool_names::SUBAGENT_MANAGE_TASK,
            original,
            changed
        ));
    }
    assert!(same_arguments(
        &Default::default(),
        crate::tool_names::SUBAGENT_LIST,
        "{}",
        "{}"
    ));
    assert!(!same_arguments(&Default::default(), "unknown", "{}", "{}"));
}

#[test]
fn evidence_aliases_are_durable_local_and_name_terminal_results_only() {
    use crate::{
        chat::{ChatMessage, ChatRole},
        model_observability::tool::ToolObservation,
        seam::ModelRequest,
    };
    use desk_agent_protocol::agent_event::ToolStatus;
    let mut child =
        PersistedAgentSession::subagent_for_test("child", "owner", "device", "parent", &[]);
    child.begin_subagent_activation().unwrap();
    child
        .begin_turn(
            "turn",
            None,
            None,
            1,
            child.turn_start_scope.clone(),
            "2026-11-26T00:00:00Z",
        )
        .unwrap();
    child.adopt_trigger(TriggerOrigin::SubAgentMailbox, "turn");
    let issuing = crate::model_message_labels::model_bound_user_message(
        "owner".into(),
        "Check".into(),
        desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        },
    )
    .unwrap()
    .data_envelope
    .unwrap();
    for (id, status, role, text) in [
        ("pending", ToolStatus::Running, ChatRole::Tool, "accepted"),
        (
            "unconfirmed",
            ToolStatus::Unknown,
            ChatRole::Tool,
            "unknown",
        ),
        (
            "first",
            ToolStatus::Completed,
            ChatRole::Tool,
            "first result",
        ),
        (
            "second",
            ToolStatus::Completed,
            ChatRole::UntrustedOutput,
            "later result",
        ),
        (
            "third",
            ToolStatus::Completed,
            ChatRole::Tool,
            r#"{"temperature":27}"#,
        ),
    ] {
        let mut result = ChatMessage::tool_result(id, id, text);
        result.role = role;
        result.tool_status = Some(status);
        result.tool_ok = Some(true);
        result.set_label(Some(
            super::super::projection::envelope(id, text, "test", std::slice::from_ref(&issuing))
                .unwrap(),
        ));
        child.conversation.push(result);
    }
    let stored = child.encode_json_for_storage().unwrap();
    let mut child = PersistedAgentSession::decode_json(&stored).unwrap();
    let mut request = ModelRequest::text_only(
        child.conversation.clone(),
        crate::prompt::ResponseFormatSpec::None,
    );
    request.use_case = crate::model_profile::ModelUseCase::Agent;
    request.ui_references = Some(child.ui_references.clone());
    let wire = crate::ui_model_ids::project_request(&request);
    for (message, status) in wire.messages[..2].iter().zip(["running", "unknown"]) {
        assert!(!message.text.contains("evidence_ref"));
        assert!(message.text.starts_with("[host_call="));
        assert!(message.text.contains(status));
    }
    for (i, message) in wire.messages[2..4].iter().enumerate() {
        let (label, body) = message.text.split_once('\n').unwrap();
        assert_eq!(label, format!("[evidence_ref=msg{}]", i + 1));
        assert!(!body.contains("host_call"));
        assert_eq!(body, child.conversation[i + 2].text);
    }
    let fields: serde_json::Value = serde_json::from_str(&wire.messages[4].text).unwrap();
    assert_eq!(fields["evidence_ref"], "msg3");
    assert_eq!(fields["temperature"], 27);
    assert!(fields.get("host_call").is_none());
    let update = |session: &PersistedAgentSession, reference: &str| {
        parse_observed(
            session,
            &call(
                crate::tool_names::SUBAGENT_REPORT,
                json!({
                    "operation":"update_task","task_id":"t","state":"done","expected_revision":1,"summary":"done",
                    "evidence_refs":["msg2",reference]
                }),
            ),
            &ToolObservation::default(),
        )
    };
    for reference in ["pending", "third", "res1", "msg4", "d1"] {
        let error = update(&child, reference).unwrap_err();
        assert!(error.message.contains("evidence_refs[1]"), "{error:?}");
    }
    let Operation::UpdateTask(parsed) = update(&child, "msg1").unwrap() else {
        panic!()
    };
    assert_eq!(parsed.evidence_refs, ["second", "first"]);
    child
        .conversation
        .retain(|message| message.message_id != "first");
    assert!(update(&child, "msg1").is_err());
    assert_eq!(child.ui_references.message_alias("third"), Some("msg3"));
}

#[test]
fn wait_device_can_omit_only_the_sole_admitted_reference() {
    let mut child = PersistedAgentSession::subagent_for_test("child", "owner", "", "parent", &[]);
    child.turn_state = crate::session::TurnState::Running;
    let wait = |child: &PersistedAgentSession, input| {
        super::parse(child, &call(crate::tool_names::SUBAGENT_WAIT_DEVICE, input))
    };
    let targets = ["a", "b"].map(|id| crate::dynamic_run::AgentInputTarget {
        reference: format!("ref-{id}"),
        device_id: id.into(),
        member_generation: Some(1),
    });
    for count in 0..=2 {
        child.input_revision += 1;
        child.bind_agent_input_targets(&targets[..count]).unwrap();
        assert_eq!(
            available_for_session(crate::tool_names::SUBAGENT_WAIT_DEVICE, &child),
            count != 0
        );
        let implicit = wait(&child, json!({}));
        assert_eq!(implicit.is_ok(), count == 1);
        if count == 1 {
            assert!(
                matches!(implicit,Ok(Operation::WaitDevice{target_ref}) if target_ref=="ref-a")
            );
        }
        assert_eq!(
            wait(&child, json!({"target_ref":"ref-a"})).is_ok(),
            count != 0
        );
        for invalid in [json!(null), json!(""), json!("ref-c"), json!("a")] {
            assert!(wait(&child, json!({"target_ref":invalid})).is_err());
        }
    }
}
