use super::*;

fn original_task_session() -> MemSession {
    let sess = seeded_executing();
    let mut inner = sess.inner.borrow_mut();
    let session = inner.as_mut().unwrap();
    session.conversation.push(replayable_calls(
        "original-proposal",
        "",
        vec![ToolCallRef {
            id: "c1".into(),
            name: "command_run".into(),
            arguments_json: r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#.into(),
        }],
    ));
    session
        .conversation
        .push(ChatMessage::background_task_running(
            "accepted-status",
            "c1",
            "exec_task9",
            desk_agent_protocol::exec::ExecRunMode::Foreground,
        ));
    drop(inner);
    sess
}

fn waiter() -> ScriptModel {
    ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    }
}

fn failed_receipt() -> WaitOutcome {
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "original native failure".into(),
        image_data_url: None,
        document_preview: None,
    };
    WaitOutcome::FailedWithReceipt {
        action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
        original_call_id: "c1".into(),
        data_envelope: original_results::original(&output, false),
        output,
        event_id: "work:8:done".into(),
    }
}

#[tokio::test]
async fn failed_background_receipt_stops_open_group_then_delivers_original_failure() {
    let sess = original_task_session();
    let mut first = tool_use_args(
        "c2",
        "background_wait_task",
        r#"{"background_task_id":"exec_task9"}"#,
    );
    first.tool_calls.push(ToolCall {
        id: "c3".into(),
        name: "command_run".into(),
        arguments_json: r#"{"shell":"bash","command":"pwd","timeout_ms":10000}"#.into(),
    });
    let model = ScriptModel {
        turns: RefCell::new(
            [
                first,
                tool_use_args(
                    "c4",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("failed"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(vec![], vec![failed_receipt(), failed_receipt()]);
    let reg = wait_reg();
    let clock = || "t".to_string();
    let events = Rc::new(RefCell::new(vec![]));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "wait then run the next action"),
        &mut EventLog(events.clone()),
    )
    .await
    .unwrap();
    assert!(scripted.exec_calls.borrow().is_empty());
    assert_eq!(scripted.acks.borrow().as_slice(), ["work:8:done"]);
    assert!(
        !model.requests.borrow()[1]
            .messages
            .iter()
            .any(|m| m.message_id == "work:8:done")
    );
    let saved = sess.inner.borrow();
    let session = saved.as_ref().unwrap();
    assert_eq!(session.execution_state, ExecutionState::None);
    let messages = &session.conversation;
    let original = messages
        .iter()
        .find(|m| m.message_id == "work:8:done")
        .unwrap();
    assert_eq!(original.text, "original native failure");
    assert_eq!(
        original.tool_status,
        Some(desk_agent_protocol::agent_event::ToolStatus::Failed)
    );
    assert!(!original.is_tool_evidence());
    assert_eq!(original.tool_call_id.as_deref(), Some("c1"));
    let WaitOutcome::FailedWithReceipt { data_envelope, .. } = failed_receipt() else {
        unreachable!()
    };
    assert_eq!(original.data_envelope.as_ref(), Some(&data_envelope));
    let position = |call| {
        messages
            .iter()
            .position(|m| m.tool_call_id.as_deref() == Some(call))
            .unwrap()
    };
    assert!(position("c2") < position("c3"));
    assert!(position("c3") < position("c4"));
    assert!(
        position("c4")
            < messages
                .iter()
                .position(|m| m.message_id == "work:8:done")
                .unwrap()
    );
    assert!(
        messages[position("c3")]
            .text
            .contains("background action failed")
    );
    for id in ["c2", "c4"] {
        assert!(
            events
                .borrow()
                .iter()
                .any(|e| e.starts_with(&format!("finished:{id}:false:")))
        );
        assert!(
            !events
                .borrow()
                .iter()
                .any(|e| e.starts_with(&format!("finished:{id}:true:")))
        );
    }
}

#[tokio::test]
async fn unknown_then_late_failure_reconciles_original_anchor_without_new_execution() {
    let sess = original_task_session();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                tool_use_args(
                    "c3",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("failed"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(
        vec![],
        vec![
            WaitOutcome::UnknownWithIdentity {
                action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
                original_call_id: "c1".into(),
            },
            failed_receipt(),
        ],
    );
    let reg = wait_reg();
    let clock = || "t".to_string();
    let events = Rc::new(RefCell::new(vec![]));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "wait"),
        &mut EventLog(events.clone()),
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let session = saved.as_ref().unwrap();
    assert_eq!(session.execution_state, ExecutionState::None);
    let original: Vec<_> = session
        .conversation
        .iter()
        .filter(|m| m.tool_call_id.as_deref() == Some("c1"))
        .collect();
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].message_id, "work:8:done");
    assert_eq!(original[0].text, "original native failure");
    assert_eq!(
        original[0].tool_status,
        Some(desk_agent_protocol::agent_event::ToolStatus::Failed)
    );
    let WaitOutcome::FailedWithReceipt { data_envelope, .. } = failed_receipt() else {
        unreachable!()
    };
    assert_eq!(original[0].data_envelope.as_ref(), Some(&data_envelope));
    assert!(scripted.exec_calls.borrow().is_empty());
    assert_eq!(scripted.acks.borrow().as_slice(), ["work:8:done"]);
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| e.starts_with("finished:c3:false:"))
    );
}

#[tokio::test]
async fn failed_background_receipt_rejects_invalid_data_and_save_failures_without_ack() {
    for case in ["identity", "bytes", "label", "save"] {
        let mut sess = original_task_session();
        if case == "save" {
            sess.fail_save_with_message_id = Some("work:8:done");
        }
        let mut receipt = failed_receipt();
        let WaitOutcome::FailedWithReceipt {
            action,
            output,
            data_envelope,
            ..
        } = &mut receipt
        else {
            unreachable!()
        };
        match case {
            "identity" => action.execution_id = "wrong".into(),
            "bytes" => output.content = "changed".into(),
            "label" => data_envelope.schema_version += 1,
            "save" => {}
            _ => unreachable!(),
        }
        let model = waiter();
        let scripted = tools_with_waits(vec![], vec![receipt]);
        let reg = wait_reg();
        let clock = || "t".to_string();
        assert!(
            run_agent_turn(
                &exec_deps(&sess, &model, &scripted, &reg, &clock),
                exec_claim(),
                ChatMessage::text("u", ChatRole::User, "wait"),
                &mut NullTurnSink,
            )
            .await
            .is_err(),
            "{case}"
        );
        assert!(scripted.acks.borrow().is_empty(), "{case}");
        assert!(
            !sess
                .inner
                .borrow()
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .any(|m| m.message_id == "work:8:done"),
            "{case}"
        );
    }
}

#[tokio::test]
async fn background_receipt_wait_in_a_batch_does_not_split_or_ack_an_open_tool_group() {
    let sess = original_task_session();
    let mut first = tool_use_args(
        "c2",
        "background_wait_task",
        r#"{"background_task_id":"exec_task9"}"#,
    );
    first.tool_calls.push(ToolCall {
        id: "c3".into(),
        name: "background_wait_task".into(),
        arguments_json: r#"{"background_task_id":"exec_task9"}"#.into(),
    });
    let model = ScriptModel {
        turns: RefCell::new([first, answer("done")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "original native result".into(),
        image_data_url: None,
        document_preview: None,
    };
    let envelope = original_results::original(&output, false);
    let completed = || WaitOutcome::CompletedWithReceipt {
        action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
        original_call_id: "c1".into(),
        output: output.clone(),
        event_id: "work:8:done".into(),
        data_envelope: envelope.clone(),
    };
    let scripted = tools_with_waits(vec![], vec![completed(), completed()]);
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    assert_eq!(scripted.acks.borrow().as_slice(), ["work:8:done"]);
    assert!(scripted.exec_calls.borrow().is_empty());
    let saved = sess.inner.borrow();
    let messages = &saved.as_ref().unwrap().conversation;
    let index = |id| {
        messages
            .iter()
            .position(|m| m.tool_call_id.as_deref() == Some(id))
            .unwrap()
    };
    assert!(index("c2") < index("c3"));
    assert!(
        index("c3")
            < messages
                .iter()
                .position(|m| m.message_id == "work:8:done")
                .unwrap()
    );
    assert_eq!(
        saved.as_ref().unwrap().execution_state,
        ExecutionState::None
    );
}

#[tokio::test]
async fn background_receipt_keeps_original_call_and_label_separate_from_wait_status() {
    let sess = original_task_session();
    let model = waiter();
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "original native result".into(),
        image_data_url: None,
        document_preview: None,
    };
    let envelope = original_results::original(&output, false);
    let scripted = tools_with_waits(
        vec![],
        vec![WaitOutcome::CompletedWithReceipt {
            action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
            original_call_id: "c1".into(),
            output,
            event_id: "work:8:done".into(),
            data_envelope: envelope.clone(),
        }],
    );
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let mut saved = sess.inner.borrow_mut();
    let session = saved.as_mut().unwrap();
    assert_eq!(session.execution_state, ExecutionState::None);
    let result = session
        .conversation
        .iter()
        .find(|m| m.message_id == "work:8:done")
        .unwrap();
    assert_eq!(result.role, ChatRole::UntrustedOutput);
    assert_eq!(result.tool_call_id.as_deref(), Some("c1"));
    assert_eq!(result.background_task_id.as_deref(), Some("exec_task9"));
    assert_eq!(result.text, "original native result");
    assert_eq!(
        result.tool_status,
        Some(desk_agent_protocol::agent_event::ToolStatus::Completed)
    );
    assert!(result.is_tool_evidence());
    assert_eq!(result.data_envelope.as_ref(), Some(&envelope));
    let status = session
        .conversation
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c2"))
        .unwrap();
    assert_ne!(status.message_id, result.message_id);
    let label = status.data_envelope.as_ref().unwrap();
    assert_eq!(label.provenance.source_tool_name, "background_wait_task");
    assert_eq!(
        label.provenance.source_provider_id,
        crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
    );
    assert_eq!(
        label.provenance.source_envelope_ids.as_slice(),
        std::slice::from_ref(&envelope.envelope_id)
    );
    assert_eq!(label.retention, envelope.retention);
    assert_eq!(label.allowed_destinations, envelope.allowed_destinations);
    assert_eq!(scripted.acks.borrow().as_slice(), ["work:8:done"]);
    assert!(scripted.mutation_envelope_inputs.borrow().is_empty());
    assert!(!session.apply_completion_with_envelope(
        "work:8:done",
        "e9",
        "c1",
        "exec_task9",
        "original native result",
        Some(envelope),
        crate::seam::ToolOutputFormat::Text,
        Default::default(),
        "2026-06-20T00:02:00Z"
    ));
}

#[tokio::test]
async fn background_receipt_rejects_mismatched_identity_or_bytes_without_ack() {
    for corruption in ["work", "action", "generation", "bytes", "image", "size"] {
        let sess = original_task_session();
        let model = waiter();
        let mut output = ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "original native result".into(),
            image_data_url: None,
            document_preview: None,
        };
        let mut envelope = original_results::original(&output, false);
        let mut action = crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9");
        match corruption {
            "work" => action.work_id += 1,
            "action" => action.action_request_id = "other".into(),
            "generation" => action.execution_id = "other".into(),
            "bytes" => output.content = "changed".into(),
            "image" => output.image_data_url = Some("data:image/png;base64,AQ==".into()),
            "size" => {
                if let ContentRef::ImmutableBlob { size_bytes, .. } = &mut envelope.content {
                    *size_bytes += 1;
                }
            }
            _ => unreachable!(),
        }
        let scripted = tools_with_waits(
            vec![],
            vec![WaitOutcome::CompletedWithReceipt {
                action,
                original_call_id: "c1".into(),
                output,
                event_id: "work:8:done".into(),
                data_envelope: envelope,
            }],
        );
        let reg = wait_reg();
        let clock = || "2026-06-20T00:01:00Z".to_string();
        let result = run_agent_turn(
            &exec_deps(&sess, &model, &scripted, &reg, &clock),
            exec_claim(),
            ChatMessage::text("u", ChatRole::User, "is it done?"),
            &mut NullTurnSink,
        )
        .await;
        assert!(result.is_err(), "{corruption}");
        assert!(scripted.acks.borrow().is_empty(), "{corruption}");
        assert!(
            !sess
                .inner
                .borrow()
                .as_ref()
                .unwrap()
                .conversation
                .iter()
                .any(|m| m.message_id == "work:8:done")
        );
        assert_eq!(model.requests.borrow().len(), 1, "{corruption}");
    }
}

#[tokio::test]
async fn background_unknown_wait_retains_original_anchor_for_late_completion() {
    let sess = original_task_session();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c2",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                tool_use_args(
                    "c3",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let action = crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9");
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "late original result".into(),
        image_data_url: None,
        document_preview: None,
    };
    let envelope = original_results::original(&output, false);
    let scripted = tools_with_waits(
        vec![],
        vec![
            WaitOutcome::UnknownWithIdentity {
                action: action.clone(),
                original_call_id: "c1".into(),
            },
            WaitOutcome::CompletedWithReceipt {
                action,
                original_call_id: "c1".into(),
                output,
                event_id: "work:8:done".into(),
                data_envelope: envelope.clone(),
            },
        ],
    );
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let session = saved.as_ref().unwrap();
    let result = session
        .conversation
        .iter()
        .find(|m| m.message_id == "work:8:done")
        .unwrap();
    assert_eq!(result.tool_call_id.as_deref(), Some("c1"));
    assert_eq!(result.role, ChatRole::Tool);
    assert_eq!(result.data_envelope.as_ref(), Some(&envelope));
    assert_eq!(session.execution_state, ExecutionState::None);
    assert_eq!(scripted.acks.borrow().as_slice(), ["work:8:done"]);
    assert_eq!(
        session
            .conversation
            .iter()
            .filter(|m| m.tool_call_id.as_deref() == Some("c1"))
            .count(),
        1
    );
}

#[tokio::test]
async fn background_wait_rejects_missing_duplicate_or_wrong_original_anchor() {
    for corruption in ["missing", "duplicate", "call", "state-anchor"] {
        for completed in [false, true] {
            let sess = original_task_session();
            {
                let mut saved = sess.inner.borrow_mut();
                let session = saved.as_mut().unwrap();
                match corruption {
                    "missing" => {
                        session.conversation.pop();
                    }
                    "duplicate" => session
                        .conversation
                        .push(session.conversation.last().unwrap().clone()),
                    "call" => {
                        session.conversation.last_mut().unwrap().tool_call_id = Some("other".into())
                    }
                    "state-anchor" => {
                        session.execution_state = ExecutionState::OutcomeUnknown {
                            action: crate::session::ActionIdentity::agent_exec(
                                8,
                                "exec_task9",
                                "e9",
                            ),
                            placeholder_message_id: "missing".into(),
                            since: "t".into(),
                        }
                    }
                    _ => unreachable!(),
                }
            }
            let model = waiter();
            let action = crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9");
            let output = ToolRunOutput {
                ui_retirements: vec![],
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Text,
                content: "late original result".into(),
                image_data_url: None,
                document_preview: None,
            };
            let envelope = original_results::original(&output, false);
            let outcome = if completed {
                WaitOutcome::CompletedWithReceipt {
                    action,
                    original_call_id: "c1".into(),
                    output,
                    event_id: "work:8:done".into(),
                    data_envelope: envelope,
                }
            } else {
                WaitOutcome::UnknownWithIdentity {
                    action,
                    original_call_id: "c1".into(),
                }
            };
            let scripted = tools_with_waits(vec![], vec![outcome]);
            let reg = wait_reg();
            let clock = || "2026-06-20T00:01:00Z".to_string();
            assert!(
                run_agent_turn(
                    &exec_deps(&sess, &model, &scripted, &reg, &clock),
                    exec_claim(),
                    ChatMessage::text("u", ChatRole::User, "is it done?"),
                    &mut NullTurnSink
                )
                .await
                .is_err(),
                "{corruption}"
            );
            assert!(scripted.acks.borrow().is_empty());
            assert_ne!(
                sess.inner.borrow().as_ref().unwrap().execution_state,
                ExecutionState::None
            );
        }
    }
}

#[test]
fn background_status_inherits_proposal_boundary_without_requesting_a_native_receipt() {
    let sess = MemSession::default();
    let model = waiter();
    let scripted = tools(vec![]);
    let reg = wait_reg();
    let clock = || "t".into();
    let deps = exec_deps(&sess, &model, &scripted, &reg, &clock);
    let mut call = ToolCall {
        id: "wait".into(),
        name: "file_create_text".into(),
        arguments_json: "{}".into(),
    };
    let mut session = PersistedAgentSession::new("conv", "actor", "device", 1, exec_scope(), "t");
    let mut proposal = replayable_calls(
        "proposal",
        "",
        vec![ToolCallRef {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments_json: call.arguments_json.clone(),
        }],
    );
    let parent = original_results::original(
        &ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "proposal".into(),
            image_data_url: None,
            document_preview: None,
        },
        true,
    );
    proposal.data_envelope = Some(parent.clone());
    session.conversation.push(proposal);
    // Routing and directory defaults are added by the host after the original
    // model proposal is stored. They are not a different owner instruction.
    call.arguments_json =
        serde_json::json!({"target_ref":"a","directory_request_id":"approved-directory"})
            .to_string();
    // Placeholders are server text and register; reasons and errors stay data.
    use crate::model_content::{ModelContent, Unverified};
    use crate::model_message_labels::ServerResultSource;
    for (text, content, source, prefix) in [
        (
            "still running",
            ModelContent::constant("still running"),
            ServerResultSource::ExecutionPlaceholder,
            "composed-result-",
        ),
        (
            "outcome unknown",
            ModelContent::builder()
                .unverified(&Unverified::new("outcome unknown"))
                .build(),
            ServerResultSource::ExecutionStatus,
            "unverified-result-",
        ),
        (
            "wait error",
            ModelContent::builder()
                .text("wait error: ")
                .unverified(&Unverified::new("device text"))
                .build(),
            ServerResultSource::ExecutionStatus,
            "unverified-result-",
        ),
    ] {
        append_mutating_result(&deps, &mut session, &call, text.into(), &content, source).unwrap();
        assert!(
            session
                .conversation
                .last()
                .unwrap()
                .data_envelope
                .as_ref()
                .unwrap()
                .envelope_id
                .starts_with(prefix),
            "{text}"
        );
        let label = session
            .conversation
            .last()
            .unwrap()
            .data_envelope
            .as_ref()
            .unwrap();
        assert_eq!(
            label.provenance.source_provider_id,
            crate::dynamic_run::RUN_CONTROL_PROVIDER_ID
        );
        assert_eq!(
            label.provenance.source_envelope_ids.as_slice(),
            std::slice::from_ref(&parent.envelope_id)
        );
        assert_eq!(label.retention, parent.retention);
    }
    assert!(scripted.mutation_envelope_inputs.borrow().is_empty());
}

fn completed_receipt() -> WaitOutcome {
    let output = ToolRunOutput {
        ui_retirements: vec![],
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: "original native result".into(),
        image_data_url: None,
        document_preview: None,
    };
    WaitOutcome::CompletedWithReceipt {
        action: crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9"),
        original_call_id: "c1".into(),
        data_envelope: original_results::original(&output, false),
        output,
        event_id: "work:8:done".into(),
    }
}

/// The wait call is closed in the same save that first records the original
/// result, so a restart after that save finds no open call behind it.
#[tokio::test]
async fn the_wait_is_closed_before_the_original_result_is_first_saved() {
    let sess = original_task_session();
    {
        // An agent session externalizes the delivered result in its own save.
        let mut inner = sess.inner.borrow_mut();
        let session = inner.as_mut().unwrap();
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.focus_epoch.input_revision = 1;
        session
            .bind_agent_request_targets(vec!["device".into()])
            .unwrap();
        session.conversation[0].replay_disposition =
            Some(crate::replay::ReplayDisposition::NotRequired {
                source_context_key: SourceContextKey::derive(
                    WireProtocol::OpenAiChatCompletions,
                    "test",
                    "test",
                    "test",
                ),
            });
    }
    let model = waiter();
    let scripted = tools_with_waits(vec![], vec![completed_receipt()]);
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let saved = sess.saved_states.borrow();
    let first = saved
        .iter()
        .find(|state| {
            state
                .conversation
                .iter()
                .any(|message| message.message_id == "work:8:done")
        })
        .expect("the original result was saved");
    assert!(first.unclosed_tool_call_ids().is_empty());
    let position =
        |found: &dyn Fn(&ChatMessage) -> bool| first.conversation.iter().position(found).unwrap();
    assert!(
        position(&|m: &ChatMessage| m.tool_call_id.as_deref() == Some("c2"))
            < position(&|m: &ChatMessage| m.message_id == "work:8:done")
    );
}

/// The ids of every call in `session` with the number of `Tool` results
/// answering each.
fn tool_results_per_call(session: &PersistedAgentSession) -> Vec<(String, usize)> {
    session
        .conversation
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| {
            let results = session
                .conversation
                .iter()
                .filter(|m| m.role == ChatRole::Tool && m.tool_call_id.as_deref() == Some(&call.id))
                .count();
            (call.id.clone(), results)
        })
        .collect()
}

/// The model waits on the command it started as `c1` and names the wait
/// `c1` too. The host gives the wait its own id, so the command keeps its
/// result and the wait gets exactly one of its own.
#[tokio::test]
async fn a_wait_reusing_the_command_s_call_id_gets_its_own_result() {
    let sess = original_task_session();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c1",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(vec![], vec![completed_receipt()]);
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let session = saved.as_ref().unwrap();
    assert_eq!(
        tool_results_per_call(session),
        [("c1".to_string(), 1), ("c1-r1".to_string(), 1)]
    );
    let original = session
        .conversation
        .iter()
        .find(|m| m.message_id == "work:8:done")
        .unwrap();
    assert_eq!(original.tool_call_id.as_deref(), Some("c1"));
    assert_eq!(original.text, "original native result");
    assert_eq!(session.execution_state, ExecutionState::None);
    // The model sees the wait under the id the host gave it.
    let replayed = &model.requests.borrow()[1];
    assert!(replayed.messages.iter().any(|m| {
        m.tool_calls
            .iter()
            .any(|call| call.id == "c1-r1" && call.name == "background_wait_task")
    }));
}

/// Two waits named like the command: the first finds it still running, the
/// second finds its outcome unknown. The unknown outcome still lands on the
/// command's own start receipt.
#[tokio::test]
async fn reused_wait_ids_leave_the_command_s_receipt_the_anchor_of_an_unknown_outcome() {
    let sess = original_task_session();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c1",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                tool_use_args(
                    "c1",
                    "background_wait_task",
                    r#"{"background_task_id":"exec_task9"}"#,
                ),
                answer("unknown"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let action = crate::session::ActionIdentity::agent_exec(8, "exec_task9", "e9");
    let scripted = tools_with_waits(
        vec![],
        vec![
            WaitOutcome::StillRunning,
            WaitOutcome::UnknownWithIdentity {
                action: action.clone(),
                original_call_id: "c1".into(),
            },
        ],
    );
    let reg = wait_reg();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it done?"),
        &mut NullTurnSink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let session = saved.as_ref().unwrap();
    assert_eq!(
        tool_results_per_call(session),
        [
            ("c1".to_string(), 1),
            ("c1-r1".to_string(), 1),
            ("c1-r2".to_string(), 1)
        ]
    );
    assert!(matches!(
        session.execution_state.execution("e9"),
        Some(ExecutionState::OutcomeUnknown { action: unknown, placeholder_message_id, .. })
            if unknown == action && placeholder_message_id == "accepted-status"
    ));
}
