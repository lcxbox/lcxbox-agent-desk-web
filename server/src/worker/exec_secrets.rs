//! Owner secrets in a non-interactive command.
//!
//! The daemon admitted the plan only when every `<secret:REF>` placeholder
//! sits in the bash, sh or PowerShell script and has a released value. The
//! worker replaces each placeholder with a reference to an environment
//! variable and puts the value into the child's environment, so the shell
//! expands it as data and never parses it as script. What the command
//! reports goes back with every value replaced by its placeholder again; a
//! file change whose path holds a value is left out. Values are never logged
//! or stored.

use desk_agent_protocol::edge_exec::SecretValues;
use desk_agent_protocol::exec::{ExecFileChanges, ExecPlan, ExecShellKind, ExecSnapshotRoot};
use desk_agent_protocol::{AgentOutcome, OperationOutput};
use desk_diagnose_core::redaction::user_secrets::secret_placeholder;

/// The argv and the extra environment a plan with secrets is started with.
#[derive(Default)]
pub(crate) struct SecretLaunch {
    pub(crate) argv: Vec<String>,
    pub(crate) environment: Vec<(String, String)>,
}

impl std::fmt::Debug for SecretLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretLaunch")
            .field("argv", &self.argv)
            .field(
                "environment",
                &self.environment.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The environment variable carrying secret `reference`.
fn variable(reference: &str) -> String {
    format!("DESK_SECRET_{}", reference.to_ascii_uppercase())
}

/// Render `plan`'s argv with each placeholder in the script (the last
/// argument) turned into a reference to its variable: `${NAME}` for bash and
/// sh, which the admitted script has inside double quotes, so the value
/// expands to one word; `${env:NAME}` for PowerShell, whose braces end the
/// name even before a letter. Without secrets the argv is unchanged.
pub(crate) fn render(plan: &ExecPlan, secrets: &SecretValues) -> SecretLaunch {
    let mut argv = plan.argv.clone();
    if secrets.is_empty() {
        return SecretLaunch {
            argv,
            environment: Vec::new(),
        };
    }
    let mut environment = Vec::with_capacity(secrets.0.len());
    if let Some(script) = argv.last_mut() {
        for (reference, value) in &secrets.0 {
            let name = variable(reference);
            let expansion = match plan.shell {
                ExecShellKind::Powershell => format!("${{env:{name}}}"),
                ExecShellKind::Bash | ExecShellKind::Sh | ExecShellKind::Native => {
                    format!("${{{name}}}")
                }
            };
            *script = script.replace(&secret_placeholder(reference), &expansion);
            environment.push((name, value.clone()));
        }
    }
    SecretLaunch { argv, environment }
}

/// Secret values as bytes beside their placeholders, longest value first so a
/// value that contains another is replaced whole.
fn values(secrets: &SecretValues) -> Vec<(&[u8], String)> {
    let mut values: Vec<(&[u8], String)> = secrets
        .0
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(reference, value)| (value.as_bytes(), secret_placeholder(reference)))
        .collect();
    values.sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
    values
}

/// Replace every complete occurrence of a secret value in captured raw
/// output with its placeholder.
///
/// `incomplete` says the capture is not the whole stream: it dropped bytes
/// past its retention limit, or the stream never reached EOF. The retained
/// bytes may then end in the first part of a value whose rest was never
/// kept, so everything from the first point where more bytes could still
/// complete a value is dropped as well. A complete capture is replaced as it
/// is.
pub(crate) fn restore_placeholders(
    bytes: Vec<u8>,
    secrets: &SecretValues,
    incomplete: bool,
) -> Vec<u8> {
    let values = values(secrets);
    if values.is_empty() {
        return bytes;
    }
    replace_values(&bytes, &values, !incomplete).0
}

/// As [`restore_placeholders`] over a stream read piece by piece: `held`
/// carries the raw bytes from the first point where more bytes could still
/// complete a value, from one piece to the next. Returns what can be passed
/// on now, which is what the whole stream would have given for those bytes;
/// at `eof` nothing is held back.
pub(crate) fn restore_streaming(
    held: &mut Vec<u8>,
    piece: &[u8],
    secrets: &SecretValues,
    eof: bool,
) -> Vec<u8> {
    held.extend_from_slice(piece);
    let values = values(secrets);
    if values.is_empty() {
        return std::mem::take(held);
    }
    let (out, decided) = replace_values(held, &values, eof);
    held.drain(..decided);
    out
}

/// `bytes` with each complete value replaced, longest value first at each
/// position, and how many raw bytes that covers. Unless `end` says no bytes
/// follow, the scan stops where the rest of `bytes` begins a longer value:
/// whether that value, a shorter one inside it, or none matches there is not
/// decided until more bytes arrive.
fn replace_values(bytes: &[u8], values: &[(&[u8], String)], end: bool) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let rest = &bytes[index..];
        if !end
            && values
                .iter()
                .any(|(value, _)| value.len() > rest.len() && value.starts_with(rest))
        {
            break;
        }
        if let Some((value, placeholder)) = values.iter().find(|(value, _)| rest.starts_with(value))
        {
            out.extend_from_slice(placeholder.as_bytes());
            index += value.len();
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    (out, index)
}

/// Leave out of a command's file change report what would show a secret
/// value: a change whose path holds one is dropped and the report marked
/// incomplete; a report whose root holds one is omitted, since its roots must
/// name the sealed roots exactly.
pub(crate) fn scrub_file_changes(outcome: &mut AgentOutcome, secrets: &SecretValues) {
    let AgentOutcome::Ok(OperationOutput::Exec(output)) = outcome else {
        return;
    };
    let Some(report) = output.file_changes.as_mut() else {
        return;
    };
    let values = values(secrets);
    if values.is_empty() {
        return;
    }
    let holds_value = |text: &str| {
        values
            .iter()
            .any(|(value, _)| text.as_bytes().windows(value.len()).any(|w| w == *value))
    };
    if report.roots.iter().any(|root| match &root.root {
        ExecSnapshotRoot::Cwd { path } => holds_value(path),
        ExecSnapshotRoot::Grant {
            directory_request_id,
            ..
        } => holds_value(directory_request_id),
    }) {
        output.file_changes = None;
        return;
    }
    retain_changes(report, |path| !holds_value(path));
}

fn retain_changes(report: &mut ExecFileChanges, keep: impl Fn(&str) -> bool) {
    let before = report.changes.len();
    report.changes.retain(|change| keep(&change.path));
    if report.changes.len() != before {
        report.truncated = true;
    }
}

#[cfg(test)]
#[path = "exec_secrets_tests.rs"]
mod tests;
