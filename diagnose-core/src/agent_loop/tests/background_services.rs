//! Commands started with `run_in_background`: resident services the
//! conversation reads and stops instead of waiting for.
use super::*;
use desk_agent_protocol::exec::ExecRunMode;

fn service() -> crate::session::ActionIdentity {
    crate::session::ActionIdentity::agent_exec(8, "exec_service", "gen-service")
}

fn registry() -> Vec<RegisteredTool> {
    let mut reg = vec![
        mutating_tool("exec_command", Capability::ShellExecConfirmed),
        read_tool("read_sys", Capability::SystemInfo),
    ];
    reg.extend(crate::wait_tools::wait_tool_registry());
    reg
}

/// A session with a running background service, plus optional other tasks.
fn seeded(extra: Vec<ExecutionState>) -> MemSession {
    let mut s = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        exec_scope(),
        "2026-06-20T00:00:00Z",
    );
    let mut states = vec![ExecutionState::Executing {
        action: service(),
        run_mode: ExecRunMode::Background,
    }];
    states.extend(extra);
    s.execution_state = ExecutionState::from_states(states);
    MemSession {
        inner: RefCell::new(Some(s)),
        ..Default::default()
    }
}

fn output(content: &str) -> ToolRunOutput {
    ToolRunOutput {
        directory_registration: false,
        authorization: None,
        format: crate::seam::ToolOutputFormat::Text,
        content: content.into(),
        image_data_url: None,
        document_preview: None,
    }
}

fn result<'a>(session: &'a PersistedAgentSession, call_id: &str) -> &'a ChatMessage {
    session
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some(call_id))
        .expect("the call has a result")
}

fn advertised(model: &ScriptModel, request: usize) -> Vec<String> {
    model.requests.borrow()[request]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

#[tokio::test]
async fn an_explicit_background_command_is_a_service_that_does_not_hold_completion() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "c1",
                    "exec_command",
                    r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#,
                ),
                answer("the dev server is running"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Dispatched(service())]);
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "start the dev server"),
        &mut sink,
    )
    .await
    .unwrap();

    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert_eq!(
        saved.execution_state,
        ExecutionState::Executing {
            action: service(),
            run_mode: ExecRunMode::Background,
        }
    );
    assert!(saved.execution_state.awaited_tasks().is_empty());
    assert!(!crate::goal_continuation::completion_pending(
        saved, "control"
    ));
    let receipt: serde_json::Value = serde_json::from_str(&result(saved, "c1").text).unwrap();
    assert_eq!(receipt["background_task_id"], "exec_service");
    assert_eq!(receipt["run_in_background"], true);
    assert!(
        receipt["next_step"]
            .as_str()
            .unwrap()
            .contains("read_task_output")
    );
    // The next step offers reading and stopping the service but nothing to
    // wait for.
    let next = advertised(&model, 1);
    assert!(next.contains(&"read_task_output".to_string()), "{next:?}");
    assert!(next.contains(&"stop_task".to_string()), "{next:?}");
    assert!(!next.contains(&"wait_for_task".to_string()), "{next:?}");
}

#[tokio::test]
async fn a_command_past_the_foreground_threshold_still_holds_completion() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new([tool_use("c1", "exec_command"), answer("running")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Dispatched(service())]);
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "run it"),
        &mut sink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(!saved.execution_state.is_background_task("exec_service"));
    assert!(crate::goal_continuation::completion_pending(
        saved, "control"
    ));
    assert!(advertised(&model, 1).contains(&"wait_for_task".to_string()));
}

#[tokio::test]
async fn waiting_for_a_service_is_refused_while_a_command_beside_it_is_awaited() {
    let command = crate::session::ActionIdentity::agent_exec(9, "exec_command_task", "gen-c");
    let sess = seeded(vec![ExecutionState::Executing {
        action: command.clone(),
        run_mode: ExecRunMode::Foreground,
    }]);
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args("w1", "wait_for_task", r#"{"task_id":"exec_service"}"#),
                tool_use_args("w2", "wait_for_task", r#"{"task_id":"exec_command_task"}"#),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools_with_waits(
        vec![],
        vec![WaitOutcome::Completed {
            output: output("exit 0"),
            event_id: Some("work:9:done".into()),
        }],
    );
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "wait"),
        &mut sink,
    )
    .await
    .unwrap();
    // Only the command was waited for.
    assert_eq!(*scripted.wait_calls.borrow(), vec!["exec_command_task"]);
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert!(
        result(saved, "w1")
            .text
            .contains("long-running service started with run_in_background")
    );
    // The command settled; the service keeps running and no longer offers a wait.
    assert!(saved.execution_state.task("exec_command_task").is_none());
    assert!(saved.execution_state.is_background_task("exec_service"));
    assert!(!advertised(&model, 2).contains(&"wait_for_task".to_string()));
}

#[tokio::test]
async fn read_task_output_records_the_device_output_as_the_call_result() {
    let sess = seeded(vec![]);
    let tail = desk_agent_protocol::exec_lifecycle::ExecOutputTail {
        stdout: "VITE ready on http://localhost:5173\n".into(),
        stderr: String::new(),
        stdout_total_bytes: 40,
        stderr_total_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
    };
    let content = crate::wait_tools::task_output_content(
        "exec_service",
        crate::wait_tools::TaskOutputStatus::Running,
        &tail,
    );
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "r1",
                    "read_task_output",
                    r#"{"background_task_id":"exec_service","max_bytes":1024}"#,
                ),
                answer("it is ready"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .task_outputs
        .borrow_mut()
        .push_back(crate::seam::TaskOutputRead {
            output: output(&content),
            data_envelope: None,
            settled_event_id: None,
        });
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "is it up?"),
        &mut sink,
    )
    .await
    .unwrap();
    assert_eq!(
        *scripted.task_calls.borrow(),
        vec![("read_task_output".into(), "exec_service".into(), 1024)]
    );
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert_eq!(result(saved, "r1").text, content);
    assert_eq!(result(saved, "r1").tool_ok, Some(true));
    // Reading changes nothing.
    assert!(saved.execution_state.is_background_task("exec_service"));
    assert!(scripted.acks.borrow().is_empty());
}

#[tokio::test]
async fn a_settled_stop_is_the_call_result_and_acked_after_the_whole_group() {
    let sess = seeded(vec![]);
    {
        let mut held = sess.inner.borrow_mut();
        let session = held.as_mut().unwrap();
        session.conversation.push(ChatMessage::agent_tool_calls(
            "start-service",
            "",
            vec![ToolCallRef {
                id: "start".into(),
                name: "exec_command".into(),
                arguments_json: r#"{"run_in_background":true}"#.into(),
            }],
        ));
        session.conversation.push(
            ChatMessage::background_task_running(
                "accepted",
                "start",
                "exec_service",
                ExecRunMode::Background,
            )
            .with_tool_status(ToolStatus::Running),
        );
    }
    let mut group = tool_use_args(
        "s1",
        "stop_task",
        r#"{"background_task_id":"exec_service"}"#,
    );
    group.tool_calls.push(ToolCall {
        id: "r2".into(),
        name: "read_sys".into(),
        arguments_json: "{}".into(),
    });
    let model = ScriptModel {
        turns: RefCell::new([group, answer("stopped")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .stops
        .borrow_mut()
        .push_back(crate::seam::StopTaskOutcome::Stopped {
            action: crate::session::ActionIdentity::agent_exec(8, "exec_service", "gen-service"),
            original_call_id: "start".into(),
            failed: true,
            output: output("terminated by signal 15"),
            event_id: "work:8:done".into(),
            data_envelope: None,
        });
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "stop it and check"),
        &mut sink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    let stopped = result(saved, "s1");
    assert_eq!(
        stopped.message_id, "work:8:done",
        "keyed on the delivery id"
    );
    assert_eq!(stopped.text, "terminated by signal 15");
    assert_eq!(stopped.tool_status, Some(ToolStatus::Completed));
    assert_eq!(result(saved, "start").tool_status, Some(ToolStatus::Failed));
    assert_eq!(saved.execution_state, ExecutionState::None);
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done".to_string()]);
    // The delivery was acknowledged only after the later call of the same
    // group had run and been saved.
    assert_eq!(*scripted.ack_reads.borrow(), vec![1]);
    assert!(
        saved
            .conversation
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("r2"))
    );
}

#[tokio::test]
async fn a_turn_that_cannot_start_mutations_can_still_stop_a_service() {
    let sess = seeded(vec![]);
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "s1",
                    "stop_task",
                    r#"{"background_task_id":"exec_service"}"#,
                ),
                answer("stop requested"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .stops
        .borrow_mut()
        .push_back(crate::seam::StopTaskOutcome::StopRequested);
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    let mut claim = exec_claim();
    claim.trigger_origin = crate::session::TriggerOrigin::ExecCompletion;
    assert!(!claim.trigger_origin.allows_new_mutation());
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        claim,
        ChatMessage::text("u", ChatRole::User, "the build finished"),
        &mut sink,
    )
    .await
    .unwrap();
    let first = advertised(&model, 0);
    assert!(!first.contains(&"exec_command".to_string()), "{first:?}");
    assert!(first.contains(&"stop_task".to_string()), "{first:?}");
    assert_eq!(
        *scripted.task_calls.borrow(),
        vec![("stop_task".into(), "exec_service".into(), 0)]
    );
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    let requested: serde_json::Value = serde_json::from_str(&result(saved, "s1").text).unwrap();
    assert_eq!(requested["status"], "stop_requested");
    // The result arrives later by normal delivery.
    assert!(saved.execution_state.is_background_task("exec_service"));
    assert!(scripted.acks.borrow().is_empty());
}

/// A scheduled run's turn (fresh or conversation resume) never starts a
/// resident service: the call is refused before any authorization or
/// dispatch, the turn holds no execution and its occurrence can settle. A
/// foreground command of the same turn still runs.
#[tokio::test]
async fn a_scheduled_turn_refuses_a_background_command_before_dispatch() {
    for origin in [
        crate::session::TriggerOrigin::ScheduledTask,
        crate::session::TriggerOrigin::ScheduledContinuation,
    ] {
        let sess = MemSession::default();
        let model = ScriptModel {
            turns: RefCell::new(
                [
                    tool_use_args(
                        "c1",
                        "exec_command",
                        r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#,
                    ),
                    tool_use_args(
                        "c2",
                        "exec_command",
                        r#"{"shell":"bash","command":"npm test","timeout_ms":1000}"#,
                    ),
                    answer("done"),
                ]
                .into(),
            ),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let scripted = tools(vec![ExecOutcome::Executed {
            output: output("ok"),
            event_id: None,
            data_envelope: None,
        }]);
        let reg = registry();
        let clock = || "t".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        let mut claim = exec_claim();
        claim.trigger_origin = origin;
        run_agent_turn(
            &exec_deps(&sess, &model, &scripted, &reg, &clock),
            claim,
            ChatMessage::text("u", ChatRole::User, "run the report"),
            &mut sink,
        )
        .await
        .unwrap();
        // Only the foreground command reached the device.
        assert_eq!(*scripted.exec_calls.borrow(), vec!["c2"], "{origin:?}");
        let saved = sess.inner.borrow();
        let saved = saved.as_ref().unwrap();
        assert_eq!(
            result(saved, "c1").text,
            crate::exec_tools::SCHEDULED_SERVICE_REFUSED
        );
        assert_eq!(saved.execution_state, ExecutionState::None);
        assert!(saved.unclosed_tool_call_ids().is_empty());
    }
}

/// A conversation whose only command has finished and been delivered: no
/// task is tracked any more, the conversation still names it.
fn settled_session() -> MemSession {
    settled_session_of(&[(
        "exec_command",
        r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#,
        "exec_service",
    )])
}

/// A settled conversation whose finished tasks were started by `calls`, in
/// order: (tool name, arguments, task id).
fn settled_session_of(calls: &[(&str, &str, &str)]) -> MemSession {
    let mut s = PersistedAgentSession::new(
        "conv",
        "actor",
        "device",
        1,
        exec_scope(),
        "2026-06-20T00:00:00Z",
    );
    for (index, (name, arguments, task)) in calls.iter().enumerate() {
        s.conversation.push(ChatMessage::agent_tool_calls(
            format!("start-{index}"),
            "",
            vec![ToolCallRef {
                id: format!("c{index}"),
                name: (*name).into(),
                arguments_json: (*arguments).into(),
            }],
        ));
        s.conversation.push(ChatMessage::background_task_running(
            format!("started-{index}"),
            format!("c{index}"),
            *task,
            ExecRunMode::Background,
        ));
    }
    s.conversation
        .push(ChatMessage::text("done", ChatRole::Assistant, "it exited"));
    MemSession {
        inner: RefCell::new(Some(s)),
        ..Default::default()
    }
}

/// Only a command task has output to read: a conversation whose finished
/// tasks were all Provider reads is not offered `read_task_output`, and one
/// whose last finished task was a command is.
#[tokio::test]
async fn read_task_output_is_offered_for_a_finished_command_task_only() {
    let provider = (
        crate::tool_names::INSPECT_FILES,
        r#"{"path":"/var/log"}"#,
        "read_files",
    );
    let command = (
        "exec_command",
        r#"{"shell":"bash","command":"npm run dev","run_in_background":true}"#,
        "exec_service",
    );
    for (calls, offered) in [(vec![provider], false), (vec![provider, command], true)] {
        let sess = settled_session_of(&calls);
        let model = ScriptModel {
            turns: RefCell::new([answer("nothing to read")].into()),
            requests: Rc::new(RefCell::new(vec![])),
        };
        let scripted = tools(vec![]);
        let reg = registry();
        let clock = || "t".to_string();
        let mut sink = Collector(Rc::new(RefCell::new(String::new())));
        run_agent_turn(
            &exec_deps(&sess, &model, &scripted, &reg, &clock),
            exec_claim(),
            ChatMessage::text("u", ChatRole::User, "what happened?"),
            &mut sink,
        )
        .await
        .unwrap();
        let first = advertised(&model, 0);
        assert_eq!(
            first.contains(&"read_task_output".to_string()),
            offered,
            "{calls:?}: {first:?}"
        );
    }
}

/// After the last command exited, the next turn can still find and call
/// `read_task_output` for its final output; nothing is left to stop.
#[tokio::test]
async fn the_next_turn_reads_the_output_of_a_finished_command() {
    let sess = settled_session();
    let tail = desk_agent_protocol::exec_lifecycle::ExecOutputTail {
        stdout: "Error: port 5173 is in use\n".into(),
        stdout_total_bytes: 27,
        ..Default::default()
    };
    let content = crate::wait_tools::task_output_content(
        "exec_service",
        crate::wait_tools::TaskOutputStatus::Exited,
        &tail,
    );
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "r1",
                    "read_task_output",
                    r#"{"background_task_id":"exec_service"}"#,
                ),
                answer("the port was taken"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .task_outputs
        .borrow_mut()
        .push_back(crate::seam::TaskOutputRead {
            output: output(&content),
            data_envelope: None,
            settled_event_id: None,
        });
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "why did it stop?"),
        &mut sink,
    )
    .await
    .unwrap();
    let first = advertised(&model, 0);
    assert!(first.contains(&"read_task_output".to_string()), "{first:?}");
    assert!(!first.contains(&"stop_task".to_string()), "{first:?}");
    assert_eq!(
        *scripted.task_calls.borrow(),
        vec![(
            "read_task_output".into(),
            "exec_service".into(),
            crate::wait_tools::DEFAULT_TASK_OUTPUT_BYTES
        )]
    );
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    assert_eq!(result(saved, "r1").text, content);
    assert_eq!(result(saved, "r1").tool_ok, Some(true));
}

/// The largest read the tool accepts, two full tails full of terminal color
/// codes, is still delivered as the call's result, with its newest lines.
/// The session is an admitted personal agent session, so the result takes
/// the production delivery path that bounds a JSON result.
#[tokio::test]
async fn the_largest_read_is_delivered_whole_lines_first() {
    let mut sess = seeded(vec![]);
    sess.stored_attachments = Some(RefCell::default());
    {
        let mut inner = sess.inner.borrow_mut();
        let session = inner.as_mut().unwrap();
        session.surface = AgentSessionSurface::AiAgent;
        session.input_revision = 1;
        session.latest_input_seq = 1;
        session.focus_epoch.input_revision = 1;
        session
            .bind_agent_request_targets(vec!["device".into()])
            .unwrap();
    }
    let line = "\u{1b}[32mGET /api 200\u{1b}[0m \"ok\"\n";
    let max = desk_agent_protocol::exec_lifecycle::MAX_READ_OUTPUT_BYTES as usize;
    let full = |last: &str| {
        let mut text = line.repeat((max - last.len()) / line.len());
        text.push_str(last);
        text
    };
    let tail = desk_agent_protocol::exec_lifecycle::ExecOutputTail {
        stdout: full("stdout end\n"),
        stderr: full("stderr end\n"),
        stdout_total_bytes: 1 << 20,
        stderr_total_bytes: 1 << 20,
        stdout_truncated: true,
        stderr_truncated: true,
    };
    let content = crate::wait_tools::task_output_content(
        "exec_service",
        crate::wait_tools::TaskOutputStatus::Running,
        &tail,
    );
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "r1",
                    "read_task_output",
                    r#"{"background_task_id":"exec_service","max_bytes":32768}"#,
                ),
                answer("serving"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .task_outputs
        .borrow_mut()
        .push_back(crate::seam::TaskOutputRead {
            output: ToolRunOutput {
                directory_registration: false,
                authorization: None,
                format: crate::seam::ToolOutputFormat::Json,
                content: content.clone(),
                image_data_url: None,
                document_preview: None,
            },
            data_envelope: None,
            settled_event_id: None,
        });
    let reg = registry();
    let clock = || "2026-06-20T00:01:00Z".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "show the logs"),
        &mut sink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow().clone().unwrap();
    let recorded = result(&saved, "r1");
    assert_eq!(recorded.tool_ok, Some(true), "{}", recorded.text);
    // A result this large is delivered as stored attachments the model reads
    // on; the whole answer stays restorable behind the reference.
    let reference: serde_json::Value = serde_json::from_str(&recorded.text).unwrap();
    assert_eq!(reference["result_externalized"], true, "{}", recorded.text);
    assert!(
        !sess
            .stored_attachments
            .as_ref()
            .unwrap()
            .borrow()
            .is_empty()
    );
    // The whole answer is restored from those stored attachments alone.
    let mut restored = saved.clone();
    for message in &mut restored.conversation {
        message.resolved_result = None;
    }
    crate::conversation_attachment::delivery::resolve_session(&sess, &mut restored)
        .await
        .unwrap();
    let whole = &result(&restored, "r1")
        .resolved_result
        .as_ref()
        .expect("the whole answer is restorable")
        .text;
    assert_eq!(*whole, content);
    let value: serde_json::Value = serde_json::from_str(whole).unwrap();
    for (stream, end) in [("stdout", "stdout end\n"), ("stderr", "stderr end\n")] {
        let text = value[stream].as_str().unwrap();
        assert!(text.ends_with(end), "{stream}");
        assert!(text.starts_with(line), "{stream} starts mid-line");
        assert!(text.len() > 4096, "{stream} kept {} bytes", text.len());
        assert_eq!(value[format!("{stream}_truncated")], true);
    }
    assert_eq!(value["stdout_total_bytes"], 1 << 20);
}

#[tokio::test]
async fn a_settled_read_retires_the_task_and_acks_after_the_whole_group() {
    let sess = seeded(vec![]);
    let content = crate::wait_tools::task_output_content_with_meta(
        "exec_service",
        crate::wait_tools::TaskOutputStatus::Exited,
        &desk_agent_protocol::exec_lifecycle::ExecOutputTail {
            stdout: "done\n".into(),
            stdout_total_bytes: 5,
            ..Default::default()
        },
        Some(&crate::wait_tools::TaskTerminalMeta {
            exit_code: Some(0),
            termination_signal: None,
        }),
    )
    .0;
    let mut group = tool_use_args(
        "r1",
        "read_task_output",
        r#"{"background_task_id":"exec_service"}"#,
    );
    group.tool_calls.push(ToolCall {
        id: "r2".into(),
        name: "read_sys".into(),
        arguments_json: "{}".into(),
    });
    let model = ScriptModel {
        turns: RefCell::new([group, answer("completed")].into()),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![]);
    scripted
        .task_outputs
        .borrow_mut()
        .push_back(crate::seam::TaskOutputRead {
            output: output(&content),
            data_envelope: None,
            settled_event_id: Some("work:8:done".into()),
        });
    let reg = registry();
    let clock = || "t".to_string();
    let mut sink = Collector(Rc::new(RefCell::new(String::new())));
    run_agent_turn(
        &exec_deps(&sess, &model, &scripted, &reg, &clock),
        exec_claim(),
        ChatMessage::text("u", ChatRole::User, "did it finish?"),
        &mut sink,
    )
    .await
    .unwrap();
    let saved = sess.inner.borrow();
    let saved = saved.as_ref().unwrap();
    let read = result(saved, "r1");
    assert_ne!(
        read.message_id, "work:8:done",
        "read result keeps its own freshly minted message_id"
    );
    assert_eq!(read.text, content);
    assert_eq!(saved.execution_state, ExecutionState::None);
    assert_eq!(*scripted.acks.borrow(), vec!["work:8:done".to_string()]);
}
