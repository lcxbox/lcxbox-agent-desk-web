//! Owner secrets in the main loop: every request carries the turn's frozen
//! snapshot, and a call may only use a known secret inside a command script.
use super::*;
use crate::redaction::KnownSecrets;

const REF: &str = "abcdefghijklmnop";
const VALUE: &str = "hunter2-long-value";

fn exec_args(extra: serde_json::Value) -> String {
    let mut args = serde_json::json!({
        "shell": "bash",
        "command": format!("login --password \"<secret:{REF}>\""),
        "timeout_ms": 10000,
    });
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    args.to_string()
}

fn result_text(session: &PersistedAgentSession, call_id: &str) -> String {
    session
        .conversation
        .iter()
        .find(|message| message.tool_call_id.as_deref() == Some(call_id))
        .map(|message| message.text.clone())
        .unwrap_or_else(|| panic!("{call_id} has a result"))
}

#[tokio::test]
async fn only_a_known_secret_in_a_command_script_is_dispatched() {
    let sess = MemSession::default();
    let model = ScriptModel {
        turns: RefCell::new(
            [
                tool_use_args(
                    "unknown",
                    "exec_command",
                    &exec_args(serde_json::json!({
                        "command": "login --password \"<secret:qrstuvwxyz234567>\""
                    })),
                ),
                tool_use_args(
                    "cwd",
                    "exec_command",
                    &exec_args(serde_json::json!({"cwd": format!("/tmp/<secret:{REF}>")})),
                ),
                tool_use_args(
                    "unquoted",
                    "exec_command",
                    &exec_args(serde_json::json!({"command": format!("login <secret:{REF}>")})),
                ),
                tool_use_args(
                    "read",
                    "sysinfo",
                    &serde_json::json!({"note": format!("<secret:{REF}>")}).to_string(),
                ),
                tool_use_args("ok", "exec_command", &exec_args(serde_json::json!({}))),
                answer("done"),
            ]
            .into(),
        ),
        requests: Rc::new(RefCell::new(vec![])),
    };
    let scripted = tools(vec![ExecOutcome::Executed {
        data_envelope: None,
        output: ToolRunOutput {
            ui_retirements: vec![],
            directory_registration: false,
            authorization: None,
            format: crate::seam::ToolOutputFormat::Text,
            content: "exit_code=0".into(),
            image_data_url: None,
            document_preview: None,
        },
        event_id: None,
    }]);
    let reg = vec![
        mutating_tool("exec_command", Capability::ShellExecConfirmed),
        read_tool("sysinfo", Capability::SystemInfo),
    ];
    let clock = || "t".to_string();
    let secrets = std::sync::Arc::new(KnownSecrets::new([(REF.to_owned(), VALUE.to_owned())]));
    let mut deps = exec_deps(&sess, &model, &scripted, &reg, &clock);
    deps.known_secrets = secrets.clone();
    deps.max_same_tool_per_turn = 8;
    let outcome = run_agent_turn(
        &deps,
        exec_claim(),
        // Text that still holds the value leaves only as its placeholder.
        ChatMessage::text("u", ChatRole::User, format!("log in with {VALUE}")),
        &mut NullTurnSink,
    )
    .await
    .unwrap();

    assert_eq!(outcome, LoopOutcome::Answered("done".into()));
    assert_eq!(*scripted.exec_calls.borrow(), vec!["ok"]);
    assert!(scripted.reads.borrow().is_empty());
    let stored = sess.inner.borrow();
    let stored = stored.as_ref().unwrap();
    assert!(result_text(stored, "unknown").contains("secret_unknown"));
    assert!(result_text(stored, "cwd").contains("secret_not_allowed"));
    assert!(result_text(stored, "unquoted").contains("secret_shell_syntax"));
    assert!(result_text(stored, "read").contains("secret_not_allowed"));
    assert_eq!(result_text(stored, "ok"), "exit_code=0");

    let requests = model.requests.borrow();
    assert_eq!(requests.len(), 6);
    for request in requests.iter() {
        assert!(std::sync::Arc::ptr_eq(&request.known_secrets, &secrets));
        let projected = crate::ui_model_ids::project_request(request);
        let user = projected
            .messages
            .iter()
            .find(|message| message.message_id == "u")
            .unwrap();
        assert_eq!(user.text, format!("log in with <secret:{REF}>"));
    }
    // The per-message cost was measured on the projected text.
    let user = stored
        .conversation
        .iter()
        .find(|message| message.message_id == "u")
        .unwrap();
    let mut projected = user.clone();
    projected.prepared_context_cost.0 = None;
    projected.redact_credentials(&crate::redaction::CustomRules::none(), &secrets);
    assert_eq!(
        user.prepared_context_cost.0.as_ref().unwrap().tokens,
        crate::trim::model_context_cost(&projected)
    );
}
