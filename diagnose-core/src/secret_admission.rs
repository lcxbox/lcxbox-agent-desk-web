//! Where a model tool call may carry owner secret placeholders.
//!
//! A `<secret:REF>` placeholder only becomes its value inside the script of a
//! non-interactive bash, sh or PowerShell command, where the device passes the
//! value through an environment variable. Delegation and owner-question tools
//! may pass the placeholder itself on within the conversation. Every other
//! position is refused before dispatch, so no file write, export or stored
//! artifact ever holds a placeholder the owner meant for a command.

use serde_json::Value;

use crate::redaction::KnownSecrets;
use crate::redaction::user_secrets::{mentions_secret, secret_refs};

/// Operations that may carry placeholders unchanged within the conversation.
fn allows_pass_through(tool_name: &str, arguments: &Value) -> bool {
    match tool_name {
        crate::tool_names::ASK_USER => true,
        crate::tool_names::SUBAGENT_MANAGE_TASK => matches!(
            arguments.get("operation").and_then(Value::as_str),
            Some("assign" | "message")
        ),
        crate::tool_names::SUBAGENT_REPORT => {
            arguments.get("operation").and_then(Value::as_str) == Some("message_main")
        }
        _ => false,
    }
}

/// Why a call carrying a secret placeholder is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretAdmissionError {
    /// The placeholder is outside a command script, or the tool takes none.
    NotAllowedHere,
    /// `<secret:` text that is not a complete placeholder.
    Malformed,
    /// The reference names no secret of this conversation.
    UnknownSecret,
    /// The command requests a PTY.
    Interactive,
    /// The script uses syntax around the placeholder that cannot be judged.
    UnsafeShellSyntax,
}

impl SecretAdmissionError {
    /// Model-facing explanation; nothing was dispatched.
    pub fn message(self) -> &'static str {
        match self {
            Self::NotAllowedHere => {
                "secret_not_allowed: a <secret:REF> placeholder may appear only in the command of a non-interactive command_run (never in cwd, reason, file contents or other tools). To put a secret into a file, write it with a command. Nothing was executed."
            }
            Self::Malformed => {
                "secret_malformed: copy each <secret:REF> placeholder exactly as the owner's message shows it. Nothing was executed."
            }
            Self::UnknownSecret => {
                "secret_unknown: the placeholder names no secret the owner entered in this conversation, or it was deleted. Ask the owner to insert the secret again; never ask for it in plain text. Nothing was executed."
            }
            Self::Interactive => {
                "secret_interactive: a command using a <secret:REF> placeholder must not request a PTY. Nothing was executed."
            }
            Self::UnsafeShellSyntax => {
                "secret_shell_syntax: in bash or sh put each <secret:REF> placeholder inside double quotes, not right after a backslash, and keep that script free of comments, backticks, $(...), heredocs and line continuations; in PowerShell use it inside double quotes or as a whole argument. Simplify the command. Nothing was executed."
            }
        }
    }
}

/// Admit the parsed arguments of one call to `tool_name`. `known` holds the
/// secrets bound to this conversation; a call without `<secret:` text always
/// passes.
pub fn admit(
    tool_name: &str,
    arguments: &Value,
    known: &KnownSecrets,
) -> Result<(), SecretAdmissionError> {
    if !value_mentions_secret(arguments) {
        return Ok(());
    }
    if tool_name == crate::tool_names::COMMAND_RUN {
        return admit_command(arguments, known);
    }
    if allows_pass_through(tool_name, arguments) {
        return Ok(());
    }
    if tool_name == crate::permission_tools::REQUEST_CAPABILITY_GRANTS_TOOL_NAME {
        return admit_permission_request(arguments, known);
    }
    Err(SecretAdmissionError::NotAllowedHere)
}

/// Admit the raw JSON arguments of a call; unparsable arguments are left to
/// the normal argument validation unless they appear to contain a secret marker.
pub fn admit_call(
    call: &crate::chat::ToolCall,
    known: &KnownSecrets,
) -> Result<(), SecretAdmissionError> {
    // Parse JSON FIRST so Unicode-escaped markers such as `\u003csecret:REF\u003e`
    // cannot bypass the raw-text check before deserialization.
    match serde_json::from_str::<Value>(&call.arguments_json) {
        Ok(arguments) => {
            if !value_mentions_secret(&arguments) {
                return Ok(());
            }
            admit(&call.name, &arguments, known)
        }
        Err(_) => {
            if mentions_secret(&call.arguments_json) || raw_may_escape_secret(&call.arguments_json)
            {
                Err(SecretAdmissionError::NotAllowedHere)
            } else {
                Ok(())
            }
        }
    }
}

fn raw_may_escape_secret(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("\\u003c") && lower.contains("secret")
}

fn value_mentions_secret(value: &Value) -> bool {
    match value {
        Value::String(text) => mentions_secret(text),
        Value::Array(items) => items.iter().any(value_mentions_secret),
        Value::Object(map) => map
            .iter()
            .any(|(key, value)| mentions_secret(key) || value_mentions_secret(value)),
        _ => false,
    }
}

/// Only `items[].exact_input` of a command item may carry placeholders, under
/// the command rules.
fn admit_permission_request(
    arguments: &Value,
    known: &KnownSecrets,
) -> Result<(), SecretAdmissionError> {
    let Value::Object(map) = arguments else {
        return Err(SecretAdmissionError::NotAllowedHere);
    };
    for (key, value) in map {
        if key != "items" {
            if mentions_secret(key) || value_mentions_secret(value) {
                return Err(SecretAdmissionError::NotAllowedHere);
            }
            continue;
        }
        let Value::Array(items) = value else {
            return Err(SecretAdmissionError::NotAllowedHere);
        };
        for item in items {
            let Value::Object(item) = item else {
                return Err(SecretAdmissionError::NotAllowedHere);
            };
            for (field, value) in item {
                if !value_mentions_secret(value) && !mentions_secret(field) {
                    continue;
                }
                if field != "exact_input"
                    || item.get("tool_name").and_then(Value::as_str)
                        != Some(crate::tool_names::COMMAND_RUN)
                {
                    return Err(SecretAdmissionError::NotAllowedHere);
                }
                admit_command(value, known)?;
            }
        }
    }
    Ok(())
}

fn admit_command(arguments: &Value, known: &KnownSecrets) -> Result<(), SecretAdmissionError> {
    let Value::Object(map) = arguments else {
        return Err(SecretAdmissionError::NotAllowedHere);
    };
    if map.iter().any(|(key, value)| {
        key != "command" && (mentions_secret(key) || value_mentions_secret(value))
    }) {
        return Err(SecretAdmissionError::NotAllowedHere);
    }
    let Some(command) = map.get("command").and_then(Value::as_str) else {
        return Err(SecretAdmissionError::NotAllowedHere);
    };
    // The conversation tool takes `io_mode` as an omittable string, the
    // diagnose tool as a tagged object.
    let io_mode = match map.get("io_mode") {
        None | Some(Value::Null) => Some("non_interactive"),
        Some(Value::String(mode)) => Some(mode.as_str()),
        Some(mode) => mode.get("type").and_then(Value::as_str),
    };
    if io_mode != Some("non_interactive") {
        return Err(SecretAdmissionError::Interactive);
    }
    let shell = match map
        .get("shell")
        .and_then(Value::as_str)
        .and_then(crate::exec_tools::canonical_exec_shell)
    {
        Some("powershell" | "pwsh") => ScriptShell::PowerShell,
        // bash, sh and an unspecified shell take the stricter bash rules.
        _ => ScriptShell::Posix,
    };
    let refs = admit_script(command, shell)?;
    if refs.iter().any(|reference| !known.contains(reference)) {
        return Err(SecretAdmissionError::UnknownSecret);
    }
    Ok(())
}

/// The quoting rules a command script's placeholders follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptShell {
    /// bash or sh.
    Posix,
    PowerShell,
}

/// Admit the placeholders of one command script: every `<secret:` text is a
/// complete placeholder, quoted by the rules of `shell`. Returns the
/// references in order of appearance. The center admits a model's command
/// with it, and the device rechecks the sealed script with it.
pub fn admit_script(script: &str, shell: ScriptShell) -> Result<Vec<&str>, SecretAdmissionError> {
    let refs = secret_refs(script);
    if refs.len()
        != script
            .matches(crate::redaction::user_secrets::SECRET_PREFIX)
            .count()
    {
        return Err(SecretAdmissionError::Malformed);
    }
    let quoted = match shell {
        ScriptShell::PowerShell => powershell_placeholders_quoted(script),
        ScriptShell::Posix => posix_placeholders_quoted(script),
    };
    if quoted {
        Ok(refs)
    } else {
        Err(SecretAdmissionError::UnsafeShellSyntax)
    }
}

/// Byte offsets of every `<secret:` occurrence in `script`.
fn placeholder_starts(script: &str) -> Vec<usize> {
    script
        .match_indices(crate::redaction::user_secrets::SECRET_PREFIX)
        .map(|(start, _)| start)
        .collect()
}

/// Whether an odd number of `escape` bytes directly precedes `at`.
fn escaped(bytes: &[u8], at: usize, escape: u8) -> bool {
    bytes[..at]
        .iter()
        .rev()
        .take_while(|byte| **byte == escape)
        .count()
        % 2
        == 1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

/// bash/sh: every placeholder is inside a double-quoted string, so it expands
/// to exactly one word, and the script has none of the syntax a quote
/// tracker cannot follow.
fn posix_placeholders_quoted(script: &str) -> bool {
    let starts = placeholder_starts(script);
    let bytes = script.as_bytes();
    if starts.iter().any(|&start| escaped(bytes, start, b'\\')) {
        return false;
    }
    let mut quote = Quote::None;
    let mut next = starts.iter().peekable();
    let mut index = 0;
    while index < bytes.len() {
        if next.peek() == Some(&&index) {
            if quote != Quote::Double {
                return false;
            }
            next.next();
        }
        let byte = bytes[index];
        match quote {
            Quote::Single => {
                if byte == b'\'' {
                    quote = Quote::None;
                }
            }
            Quote::None | Quote::Double => match byte {
                b'\\' => {
                    if matches!(bytes.get(index + 1), Some(b'\n' | b'\r')) {
                        return false;
                    }
                    index += 1;
                }
                b'`' => return false,
                b'$' if bytes.get(index + 1) == Some(&b'(') => return false,
                // Fail closed on `$'` because bash treats it as ANSI-C quoting
                // while POSIX `/bin/sh` (`dash`) does not, creating a parser differential.
                b'$' if quote == Quote::None && bytes.get(index + 1) == Some(&b'\'') => {
                    return false;
                }
                b'"' => {
                    quote = if quote == Quote::Double {
                        Quote::None
                    } else {
                        Quote::Double
                    };
                }
                b'\'' if quote == Quote::None => {
                    quote = Quote::Single;
                }
                b'#' if quote == Quote::None
                    && (index == 0
                        || matches!(
                            bytes[index - 1],
                            b' ' | b'\t'
                                | b'\n'
                                | b'\r'
                                | b';'
                                | b'&'
                                | b'|'
                                | b'('
                                | b')'
                                | b'<'
                                | b'>'
                        )) =>
                {
                    return false;
                }
                b'<' if quote == Quote::None && bytes.get(index + 1) == Some(&b'<') => {
                    return false;
                }
                _ => {}
            },
        }
        index += 1;
    }
    quote == Quote::None && next.peek().is_none()
}

fn is_ps_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn is_ps_double_quote(ch: char) -> bool {
    matches!(ch, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

/// PowerShell: every placeholder is inside a double-quoted string or forms a
/// whole bare argument, and no backtick escapes it. Fail closed on comments,
/// here-strings, Unicode smart quotes, and ambiguous quoting.
fn powershell_placeholders_quoted(script: &str) -> bool {
    let starts = placeholder_starts(script);
    let bytes = script.as_bytes();
    if starts.iter().any(|&start| escaped(bytes, start, b'`')) {
        return false;
    }
    let mut quote = Quote::None;
    let mut next = starts.iter().peekable();
    let mut chars = script.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if let Some(&&start) = next.peek()
            && start == index
        {
            let end = script[start..]
                .find('>')
                .map_or(script.len(), |end| start + end + 1);
            let whole_argument = (start == 0
                || matches!(bytes[start - 1], b' ' | b'\t' | b'\n' | b'\r'))
                && bytes
                    .get(end)
                    .is_none_or(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|'));
            if !(quote == Quote::Double || (quote == Quote::None && whole_argument)) {
                return false;
            }
            next.next();
        }
        match quote {
            Quote::Single => {
                if is_ps_single_quote(ch) {
                    // Doubled single quote inside single-quoted literal is an escaped quote.
                    if let Some(&(_, next_ch)) = chars.peek()
                        && is_ps_single_quote(next_ch)
                    {
                        chars.next();
                    } else {
                        quote = Quote::None;
                    }
                }
            }
            Quote::None | Quote::Double => {
                if quote == Quote::None {
                    // Fail closed on PowerShell line comments (`#`), block comments (`<#`),
                    // and here-strings (`@'`, `@"`).
                    if ch == '#' {
                        return false;
                    }
                    if ch == '<' && chars.peek().is_some_and(|&(_, next_ch)| next_ch == '#') {
                        return false;
                    }
                    if ch == '@'
                        && chars.peek().is_some_and(|&(_, next_ch)| {
                            is_ps_single_quote(next_ch) || is_ps_double_quote(next_ch)
                        })
                    {
                        return false;
                    }
                }
                if ch == '`' {
                    chars.next();
                } else if is_ps_double_quote(ch) {
                    if quote == Quote::Double {
                        // Doubled double quote inside double-quoted literal is an escaped quote.
                        if let Some(&(_, next_ch)) = chars.peek()
                            && is_ps_double_quote(next_ch)
                        {
                            chars.next();
                        } else {
                            quote = Quote::None;
                        }
                    } else {
                        quote = Quote::Double;
                    }
                } else if quote == Quote::None && is_ps_single_quote(ch) {
                    quote = Quote::Single;
                }
            }
        }
    }
    quote == Quote::None && next.peek().is_none()
}

#[cfg(test)]
mod tests;
