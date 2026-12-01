use serde_json::{Value, json};

use super::*;

const REF: &str = "abcdefghijklmnop";
const OTHER: &str = "qrstuvwxyz234567";

fn known() -> KnownSecrets {
    KnownSecrets::new([(REF.to_owned(), "the-real-value".to_owned())])
}

fn placeholder() -> String {
    format!("<secret:{REF}>")
}

fn exec(shell: &str, command: &str) -> Value {
    json!({"command": command, "shell": shell, "io_mode": {"type": "non_interactive"}})
}

fn admit_exec(shell: &str, command: &str) -> Result<(), SecretAdmissionError> {
    admit("exec_command", &exec(shell, command), &known())
}

#[test]
fn calls_without_secrets_always_pass() {
    assert_eq!(
        admit("write_text_file", &json!({"content": "hello"}), &known()),
        Ok(())
    );
    assert_eq!(admit_exec("bash", "echo $(date) # note"), Ok(()));
}

#[test]
fn only_the_command_field_of_a_non_interactive_command_may_carry_a_secret() {
    let p = placeholder();
    assert_eq!(
        admit_exec(
            "bash",
            &format!("curl -H \"Authorization: Bearer {p}\" https://api.example.com")
        ),
        Ok(())
    );
    for (field, value) in [("cwd", json!(p)), ("reason", json!(format!("use {p}")))] {
        let mut arguments = exec("bash", &format!("echo \"{p}\""));
        arguments[field] = value;
        assert_eq!(
            admit("exec_command", &arguments, &known()),
            Err(SecretAdmissionError::NotAllowedHere),
            "{field}"
        );
    }
    let mut pty = exec("bash", &format!("echo \"{p}\""));
    pty["io_mode"] = json!({"type": "pty", "initial_rows": 24, "initial_cols": 80});
    assert_eq!(
        admit("exec_command", &pty, &known()),
        Err(SecretAdmissionError::Interactive)
    );
    // The conversation tool's string form, omitted or explicit.
    let mut conversation = exec("bash", &format!("echo \"{p}\""));
    conversation.as_object_mut().unwrap().remove("io_mode");
    assert_eq!(admit("exec_command", &conversation, &known()), Ok(()));
    conversation["io_mode"] = json!("non_interactive");
    assert_eq!(admit("exec_command", &conversation, &known()), Ok(()));
    conversation["io_mode"] = json!("pty");
    assert_eq!(
        admit("exec_command", &conversation, &known()),
        Err(SecretAdmissionError::Interactive)
    );
    assert_eq!(
        admit_exec("bash", &format!("echo \"<secret:{OTHER}>\"")),
        Err(SecretAdmissionError::UnknownSecret)
    );
    assert_eq!(
        admit_exec("bash", "echo \"<secret:in1>\""),
        Err(SecretAdmissionError::Malformed)
    );
}

#[test]
fn bash_requires_a_reliably_double_quoted_placeholder() {
    let p = placeholder();
    for shell in ["bash", "sh", "auto"] {
        assert_eq!(
            admit_exec(shell, &format!("printf '%s' \"x{p}y\" | wc -c")),
            Ok(())
        );
        for command in [
            format!("echo {p}"),
            format!("echo '{p}'"),
            format!("echo \"\\{p}\""),
            format!("echo \"{p}\" # done"),
            format!("echo \"{p}\" `id`"),
            format!("echo \"$(id) {p}\""),
            format!("cat <<EOF\n\"{p}\"\nEOF"),
            format!("echo \"{p}\" \\\n  next"),
            format!("echo \"{p}"),
        ] {
            assert_eq!(
                admit_exec(shell, &command),
                Err(SecretAdmissionError::UnsafeShellSyntax),
                "{shell}: {command}"
            );
        }
    }
    // An even number of backslashes leaves the expansion intact.
    assert_eq!(admit_exec("bash", &format!("echo \"\\\\{p}\"")), Ok(()));
    // A literal `#` inside a word and `$(` inside single quotes are fine.
    assert_eq!(
        admit_exec("bash", &format!("echo a#b '$(x)' \"{p}\"")),
        Ok(())
    );
}

#[test]
fn powershell_accepts_double_quotes_or_a_whole_argument() {
    let p = placeholder();
    for shell in ["powershell", "pwsh"] {
        for command in [
            format!("Invoke-RestMethod -Headers @{{Authorization=\"Bearer {p}\"}} -Uri https://x"),
            format!("Set-Content -Path a.txt -Value {p}"),
            format!("& tool.exe {p}; echo done"),
        ] {
            assert_eq!(admit_exec(shell, &command), Ok(()), "{command}");
        }
        for command in [
            format!("echo '{p}'"),
            format!("echo x{p}"),
            format!("echo \"`{p}\""),
        ] {
            assert_eq!(
                admit_exec(shell, &command),
                Err(SecretAdmissionError::UnsafeShellSyntax),
                "{command}"
            );
        }
    }
}

#[test]
fn delegation_and_question_tools_pass_placeholders_through() {
    let p = placeholder();
    for tool in [
        "assign_subagent_task",
        "message_subagent",
        "message_main",
        "ask_user",
    ] {
        assert_eq!(
            admit(tool, &json!({"text": format!("use {p}")}), &known()),
            Ok(())
        );
    }
    for tool in [
        "create_text_file",
        "update_text_file",
        "fetch_public_web_page",
        "remember",
        "manage_schedule",
        "type_text",
    ] {
        assert_eq!(
            admit(tool, &json!({"content": format!("x {p}")}), &known()),
            Err(SecretAdmissionError::NotAllowedHere),
            "{tool}"
        );
    }
}

#[test]
fn a_permission_request_admits_only_a_command_item_script() {
    let p = placeholder();
    let request = |tool: &str, exact_input: Value, reason: &str| json!({"items": [{"item_id": "a", "tool_name": tool, "exact_input": exact_input, "reason": reason}]});
    let good = request(
        "exec_command",
        exec("bash", &format!("echo \"{p}\"")),
        "why",
    );
    assert_eq!(admit("request_permissions", &good, &known()), Ok(()));
    let unsafe_script = request("exec_command", exec("bash", &format!("echo {p}")), "why");
    assert_eq!(
        admit("request_permissions", &unsafe_script, &known()),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    let in_reason = request("exec_command", exec("bash", "echo ok"), &format!("use {p}"));
    assert_eq!(
        admit("request_permissions", &in_reason, &known()),
        Err(SecretAdmissionError::NotAllowedHere)
    );
    let other_tool = request("create_text_file", json!({"content": p}), "why");
    assert_eq!(
        admit("request_permissions", &other_tool, &known()),
        Err(SecretAdmissionError::NotAllowedHere)
    );
}

#[test]
fn raw_call_arguments_are_parsed_once() {
    let call = |name: &str, arguments: String| crate::chat::ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments_json: arguments,
    };
    assert_eq!(
        admit_call(&call("exec_command", "{not json".into()), &known()),
        Ok(())
    );
    assert_eq!(
        admit_call(
            &call(
                "exec_command",
                exec("bash", &format!("echo {}", placeholder())).to_string()
            ),
            &known()
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_call(
            &call(
                "exec_command",
                exec("bash", &format!("echo \"{}\"", placeholder())).to_string()
            ),
            &KnownSecrets::default()
        ),
        Err(SecretAdmissionError::UnknownSecret)
    );
}

#[test]
fn a_script_is_admitted_on_its_own_with_its_references() {
    let p = placeholder();
    let other = format!("<secret:{OTHER}>");
    assert_eq!(
        admit_script(
            &format!("curl -u \"me:{p}\" \"{other}\""),
            ScriptShell::Posix
        ),
        Ok(vec![REF, OTHER])
    );
    assert_eq!(
        admit_script(&format!("Invoke-X -Token {p}"), ScriptShell::PowerShell),
        Ok(vec![REF])
    );
    assert_eq!(
        admit_script(&format!("echo {p}"), ScriptShell::Posix),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script("echo \"<secret:short>\"", ScriptShell::Posix),
        Err(SecretAdmissionError::Malformed)
    );
    assert_eq!(admit_script("echo plain", ScriptShell::Posix), Ok(vec![]));
}
