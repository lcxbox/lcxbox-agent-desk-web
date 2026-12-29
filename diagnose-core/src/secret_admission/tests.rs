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
    admit("command_run", &exec(shell, command), &known())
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
            admit("command_run", &arguments, &known()),
            Err(SecretAdmissionError::NotAllowedHere),
            "{field}"
        );
    }
    let mut pty = exec("bash", &format!("echo \"{p}\""));
    pty["io_mode"] = json!({"type": "pty", "initial_rows": 24, "initial_cols": 80});
    assert_eq!(
        admit("command_run", &pty, &known()),
        Err(SecretAdmissionError::Interactive)
    );
    // The conversation tool's string form, omitted or explicit.
    let mut conversation = exec("bash", &format!("echo \"{p}\""));
    conversation.as_object_mut().unwrap().remove("io_mode");
    assert_eq!(admit("command_run", &conversation, &known()), Ok(()));
    conversation["io_mode"] = json!("non_interactive");
    assert_eq!(admit("command_run", &conversation, &known()), Ok(()));
    conversation["io_mode"] = json!("pty");
    assert_eq!(
        admit("command_run", &conversation, &known()),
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
    for (tool, args) in [
        (
            "subagent_manage_task",
            json!({"operation": "assign", "text": format!("use {p}")}),
        ),
        (
            "subagent_manage_task",
            json!({"operation": "message", "text": format!("use {p}")}),
        ),
        (
            "subagent_report",
            json!({"operation": "message_main", "text": format!("use {p}")}),
        ),
        ("ask_user", json!({"text": format!("use {p}")})),
    ] {
        assert_eq!(admit(tool, &args, &known()), Ok(()), "{tool} {args}");
    }
    for (tool, args) in [
        (
            "subagent_manage_task",
            json!({"operation": "cancel", "text": format!("use {p}")}),
        ),
        ("subagent_manage_task", json!({"text": format!("use {p}")})),
        (
            "subagent_report",
            json!({"operation": "update_task", "text": format!("use {p}")}),
        ),
        ("subagent_report", json!({"text": format!("use {p}")})),
    ] {
        assert_eq!(
            admit(tool, &args, &known()),
            Err(SecretAdmissionError::NotAllowedHere),
            "{tool} {args}"
        );
    }
    for tool in [
        "file_create_text",
        "file_update_text",
        "web_fetch_page",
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
    let good = request("command_run", exec("bash", &format!("echo \"{p}\"")), "why");
    assert_eq!(admit("request_permissions", &good, &known()), Ok(()));
    let unsafe_script = request("command_run", exec("bash", &format!("echo {p}")), "why");
    assert_eq!(
        admit("request_permissions", &unsafe_script, &known()),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    let in_reason = request("command_run", exec("bash", "echo ok"), &format!("use {p}"));
    assert_eq!(
        admit("request_permissions", &in_reason, &known()),
        Err(SecretAdmissionError::NotAllowedHere)
    );
    let other_tool = request("file_create_text", json!({"content": p}), "why");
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
        admit_call(&call("command_run", "{not json".into()), &known()),
        Ok(())
    );
    assert_eq!(
        admit_call(
            &call(
                "command_run",
                exec("bash", &format!("echo {}", placeholder())).to_string()
            ),
            &known()
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_call(
            &call(
                "command_run",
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

#[test]
fn json_unicode_escaped_secret_cannot_bypass_admit_call() {
    let call = |name: &str, arguments: String| crate::chat::ToolCall {
        id: "c".into(),
        name: name.into(),
        arguments_json: arguments,
    };
    let escaped_args = format!(r#"{{"shell":"bash","command":"echo \\u003csecret:{REF}\\u003e"}}"#);
    // Double-escaped string literal is literal text; single JSON escape decodes to `<secret:...>`.
    assert_eq!(
        admit_call(&call("command_run", escaped_args), &known()),
        Ok(())
    );
    let real_unicode_escape =
        format!(r#"{{"shell":"bash","command":"echo \u003csecret:{REF}\u003e"}}"#);
    assert_eq!(
        admit_call(&call("command_run", real_unicode_escape), &known()),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    let upper_escape = format!(r#"{{"shell":"bash","command":"echo \u003Csecret:{REF}>"}}"#);
    assert_eq!(
        admit_call(&call("command_run", upper_escape), &KnownSecrets::default()),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    // Unparsable JSON that looks like an escaped secret fails closed.
    assert_eq!(
        admit_call(
            &call("command_run", format!(r#"{{"cmd":"\u003csecret:{REF}"#)),
            &known()
        ),
        Err(SecretAdmissionError::NotAllowedHere)
    );
}

#[test]
fn posix_and_powershell_quoting_edge_cases_fail_closed() {
    let p = placeholder();
    // POSIX `$'...'` fails closed to avoid bash-vs-`/bin/sh` (`dash`) parser differentials.
    assert_eq!(
        admit_script(&format!("echo $'it\\'s' {p}"), ScriptShell::Posix),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(
            &format!("echo $'a\\' \"' \"{p}\" $'\"a\\''"),
            ScriptShell::Posix
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    // POSIX comment boundary immediately after `<` or `>`.
    assert_eq!(
        admit_script(&format!("cat<#bar \"{p}\""), ScriptShell::Posix),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(&format!("echo ok>#comment \"{p}\""), ScriptShell::Posix),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    // PowerShell comments, block comments, here-strings, doubled quotes, and smart quotes.
    assert_eq!(
        admit_script(
            &format!("Write-Host ok # comment\nWrite-Host \"{p}\""),
            ScriptShell::PowerShell
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(
            &format!("<# block #> Write-Host \"{p}\""),
            ScriptShell::PowerShell
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(&format!("@\"\n{p}\n\"@"), ScriptShell::PowerShell),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(
            &format!("Write-Host 'it''s' '{p}'"),
            ScriptShell::PowerShell
        ),
        Err(SecretAdmissionError::UnsafeShellSyntax)
    );
    assert_eq!(
        admit_script(
            &format!("Write-Host \u{201C}{p}\u{201D}"),
            ScriptShell::PowerShell
        ),
        Ok(vec![REF])
    );
}
