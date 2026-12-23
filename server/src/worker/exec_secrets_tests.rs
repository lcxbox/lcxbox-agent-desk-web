use super::*;
use crate::worker::exec::execute_plan_cancellable;
use crate::worker::exec_sandbox::ExecLaunch;
use desk_agent_protocol::exec::{
    ApprovalId, ExecExecutionBasis, ExecFileChange, ExecFileChangeKind, ExecFileChangeRoot,
    ExecIoMode, ExecRequestId, ExecSandboxMode, ExecSnapshotOutcome,
};
use desk_agent_protocol::{ExecOutput, ExecOutputStreams, RiskLevel};

const REF: &str = "abcdefghijklmnop";
const OTHER: &str = "qrstuvwxyz234567";

fn secrets(entries: &[(&str, &str)]) -> SecretValues {
    SecretValues(
        entries
            .iter()
            .map(|(reference, value)| (reference.to_string(), value.to_string()))
            .collect(),
    )
}

fn placeholder(reference: &str) -> String {
    secret_placeholder(reference)
}

fn shell_plan(shell: ExecShellKind, program: &str, argv: Vec<String>) -> ExecPlan {
    ExecPlan {
        exec_request_id: ExecRequestId("exec_secret".into()),
        execution_generation: format!("gen_secret_{}", uuid::Uuid::new_v4()),
        program: program.into(),
        argv,
        cwd: None,
        shell,
        risk: RiskLevel::Low,
        io_mode: ExecIoMode::NonInteractive,
        execution_basis: ExecExecutionBasis::OwnerBlocklistOnly,
        template_id: String::new(),
        approval_id: ApprovalId("approval".into()),
        authorization: Default::default(),
        fingerprint: "fp".into(),
        timeout_ms: 10_000,
        max_stdout_bytes: 65_536,
        max_stderr_bytes: 65_536,
        containment: Default::default(),
        snapshot_roots: Vec::new(),
        sandbox_mode: ExecSandboxMode::Unrestricted,
        run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
    }
}

fn bash_plan(script: &str) -> ExecPlan {
    shell_plan(
        ExecShellKind::Bash,
        "bash",
        vec!["-c".into(), script.to_owned()],
    )
}

async fn run(plan: &ExecPlan, secrets: &SecretValues) -> AgentOutcome {
    execute_plan_cancellable(plan, secrets, ExecLaunch::Unrestricted, |_| {}, None).await
}

fn exec_output(outcome: &AgentOutcome) -> &ExecOutput {
    match outcome {
        AgentOutcome::Ok(OperationOutput::Exec(output)) => output,
        other => panic!("expected exec output, got {other:?}"),
    }
}

#[cfg(unix)]
fn streams(output: &ExecOutput) -> (&str, &str, bool) {
    match &output.streams {
        ExecOutputStreams::Split {
            stdout,
            stderr,
            stdout_truncated,
            ..
        } => (stdout, stderr, *stdout_truncated),
        ExecOutputStreams::PtyCombined { .. } => panic!("unexpected PTY output"),
    }
}

#[test]
fn placeholders_become_variable_references_per_shell() {
    let values = secrets(&[(REF, "v1"), (OTHER, "v2")]);
    let script = format!(
        "curl -u \"me:{}\" \"{}x\"",
        placeholder(REF),
        placeholder(OTHER)
    );
    for (shell, expected) in [
        (
            ExecShellKind::Bash,
            "curl -u \"me:${DESK_SECRET_ABCDEFGHIJKLMNOP}\" \"${DESK_SECRET_QRSTUVWXYZ234567}x\"",
        ),
        (
            ExecShellKind::Sh,
            "curl -u \"me:${DESK_SECRET_ABCDEFGHIJKLMNOP}\" \"${DESK_SECRET_QRSTUVWXYZ234567}x\"",
        ),
        (
            ExecShellKind::Powershell,
            "curl -u \"me:${env:DESK_SECRET_ABCDEFGHIJKLMNOP}\" \"${env:DESK_SECRET_QRSTUVWXYZ234567}x\"",
        ),
    ] {
        let plan = shell_plan(shell, "shell", vec!["-c".into(), script.clone()]);
        let launch = render(&plan, &values);
        assert_eq!(launch.argv, vec!["-c".to_owned(), expected.to_owned()]);
        assert_eq!(
            launch.environment,
            vec![
                ("DESK_SECRET_ABCDEFGHIJKLMNOP".to_owned(), "v1".to_owned()),
                ("DESK_SECRET_QRSTUVWXYZ234567".to_owned(), "v2".to_owned()),
            ]
        );
        // The launch's own Debug output names variables, never values.
        assert!(!format!("{launch:?}").contains("v1"));
    }
    let plan = bash_plan("echo plain");
    let launch = render(&plan, &SecretValues::default());
    assert_eq!(launch.argv, plan.argv);
    assert!(launch.environment.is_empty());
}

#[test]
fn complete_output_has_every_value_replaced() {
    let values = secrets(&[(REF, "hunter2"), (OTHER, "hunter2-extended")]);
    let restored = restore_placeholders(
        b"a=hunter2 b=hunter2-extended c=hunter".to_vec(),
        &values,
        false,
    );
    assert_eq!(
        String::from_utf8(restored).unwrap(),
        format!("a={} b={} c=hunter", placeholder(REF), placeholder(OTHER))
    );
}

#[test]
fn an_incomplete_capture_drops_only_a_trailing_partial_value() {
    let long = "L".repeat(40) + "-long-secret-value";
    let other = "another-secret-value-0123456789";
    let values = secrets(&[(REF, &long), (OTHER, other)]);

    // Several long values shrink to placeholders, then the retained bytes end
    // in the first half of a value whose rest was dropped.
    let mut bytes = Vec::new();
    for _ in 0..3 {
        bytes.extend_from_slice(long.as_bytes());
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(&other.as_bytes()[..other.len() / 2]);
    let restored = String::from_utf8(restore_placeholders(bytes.clone(), &values, true)).unwrap();
    assert_eq!(restored, format!("{0}\n{0}\n{0}\n", placeholder(REF)));
    // The same bytes as a complete stream are what the command printed.
    let complete = String::from_utf8(restore_placeholders(bytes, &values, false)).unwrap();
    assert!(complete.ends_with(&other[..other.len() / 2]));

    // A value that ends exactly at the end of the buffer is replaced whole and
    // nothing before it is dropped.
    let at_end = format!("x {other}");
    assert_eq!(
        String::from_utf8(restore_placeholders(at_end.into_bytes(), &values, true)).unwrap(),
        format!("x {}", placeholder(OTHER))
    );

    // A trailing run that begins no value stays.
    assert_eq!(
        restore_placeholders(b"plain tail".to_vec(), &values, true),
        b"plain tail".to_vec()
    );
    // A one-byte value is replaced wherever it occurs.
    assert_eq!(
        String::from_utf8(restore_placeholders(
            b"a-b-a".to_vec(),
            &secrets(&[(REF, "a")]),
            false
        ))
        .unwrap(),
        format!("{0}-b-{0}", placeholder(REF))
    );
}

fn change(path: &str) -> ExecFileChange {
    ExecFileChange {
        recreation: None,
        path: path.into(),
        root: 0,
        kind: ExecFileChangeKind::Added,
        before_sha256: None,
        after_sha256: None,
        size_bytes: 1,
        protected: false,
    }
}

fn report_outcome(cwd: &str, paths: &[&str]) -> AgentOutcome {
    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started: true,
        exit_code: Some(0),
        termination_signal: None,
        failure: None,
        diagnostics: Vec::new(),
        streams: ExecOutputStreams::Split {
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
        },
        duration_ms: 1,
        redactions: Vec::new(),
        file_changes: Some(ExecFileChanges {
            snapshot: ExecSnapshotOutcome::Taken,
            recovery_id: Some("b".repeat(64)),
            started_at_unix_ms: 1,
            finished_at_unix_ms: 2,
            roots: vec![ExecFileChangeRoot {
                root: ExecSnapshotRoot::Cwd { path: cwd.into() },
                directory: desk_agent_protocol::computer_use::ObjectRef {
                    token: "token".into(),
                    snapshot_id: "snapshot".into(),
                    object_kind: desk_agent_protocol::computer_use::ObjectKind::Directory,
                    expires_at: String::new(),
                },
            }],
            changes: paths.iter().map(|path| change(path)).collect(),
            truncated: false,
        }),
    }))
}

#[test]
fn a_changed_path_naming_a_value_is_left_out_of_the_report() {
    let values = secrets(&[(REF, "synthetic-secret")]);
    let mut outcome = report_outcome("/work", &["notes/synthetic-secret.txt", "plain.txt"]);
    scrub_file_changes(&mut outcome, &values);
    let report = exec_output(&outcome).file_changes.as_ref().unwrap();
    assert_eq!(
        report
            .changes
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["plain.txt"]
    );
    assert!(report.truncated);
    report
        .validate_for(&[ExecSnapshotRoot::Cwd {
            path: "/work".into(),
        }])
        .unwrap();

    // Without a value in any path the report is untouched.
    let mut untouched = report_outcome("/work", &["plain.txt"]);
    scrub_file_changes(&mut untouched, &values);
    assert!(
        !exec_output(&untouched)
            .file_changes
            .as_ref()
            .unwrap()
            .truncated
    );

    // A root naming a value takes the whole report with it.
    let mut outcome = report_outcome("/home/synthetic-secret/work", &["plain.txt"]);
    scrub_file_changes(&mut outcome, &values);
    assert!(exec_output(&outcome).file_changes.is_none());
}

/// A password with quotes, a command substitution, spaces and a newline
/// reaches the command as one argument, verbatim, and is never executed.
#[cfg(unix)]
#[tokio::test]
async fn bash_receives_a_hostile_value_as_one_verbatim_argument() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("injected");
    let seen = dir.path().join("seen");
    let value = format!(
        "p a\"ss' $(touch {}) `id` \\\" ;\nsecond line",
        marker.display()
    );
    let values = secrets(&[(REF, &value)]);
    let p = placeholder(REF);
    let script = format!(
        "count() {{ printf 'argc=%s\\n' \"$#\"; }}; count \"{p}\"; printf '%s' \"{p}\" > \"{}\"; printf 'echo:%s\\n' \"{p}\"; printf 'err:%s\\n' \"{p}\" >&2",
        seen.display()
    );
    assert_eq!(
        desk_diagnose_core::secret_admission::admit_script(
            &script,
            desk_diagnose_core::secret_admission::ScriptShell::Posix
        ),
        Ok(vec![REF, REF, REF, REF])
    );
    let outcome = run(&bash_plan(&script), &values).await;
    let output = exec_output(&outcome);
    assert_eq!(output.exit_code, Some(0), "{output:?}");
    let (stdout, stderr, truncated) = streams(output);
    assert!(stdout.contains("argc=1\n"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), value);
    assert!(!marker.exists(), "the value was executed");
    assert!(stdout.contains(&format!("echo:{p}\n")), "{stdout}");
    assert!(stderr.contains(&format!("err:{p}\n")), "{stderr}");
    assert!(!truncated);

    // Nothing the worker hands back over IPC (and the daemon writes to its
    // ledger) carries the value.
    let message = desk_ipc_protocol::message::WorkerToService::ExecutionCompleted(
        desk_ipc_protocol::message::ExecResultIpcPayload {
            request_id: "secret-run".into(),
            connection_id: None,
            result: desk_agent_protocol::exec::ExecResultPayload {
                exec_request_id: ExecRequestId("exec_secret".into()),
                outcome: outcome.clone(),
            },
            audit_source_request_id: None,
        },
    );
    let json = serde_json::to_string(&message).unwrap();
    assert!(!json.contains("second line"), "{json}");
    assert!(!json.contains("p a\\\"ss"), "{json}");
    let ledger = serde_json::to_string(&outcome).unwrap();
    assert!(!ledger.contains("second line"));
    let wire = wincode::serialize(&message).unwrap();
    assert!(
        !wire
            .windows(value.len())
            .any(|window| window == value.as_bytes())
    );
    assert!(!wire.windows(11).any(|window| window == b"second line"));
}

/// Shell variables are expanded from the child's environment, so a value
/// right before more text in the same word stays intact.
#[cfg(unix)]
#[tokio::test]
async fn sh_expands_the_value_inside_a_larger_word() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let values = secrets(&[(REF, "tok en")]);
    let script = format!(
        "printf '%s' \"Bearer {}abc\" > \"{}\"",
        placeholder(REF),
        seen.display()
    );
    let plan = shell_plan(ExecShellKind::Sh, "sh", vec!["-c".into(), script]);
    let outcome = run(&plan, &values).await;
    assert_eq!(exec_output(&outcome).exit_code, Some(0));
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "Bearer tok enabc");
}

/// The output is cut back to its retention limit with values that shrank to
/// placeholders ahead of a value whose rest was dropped: the partial value
/// is not reported.
#[cfg(unix)]
#[tokio::test]
async fn a_value_cut_by_the_retention_limit_does_not_leak() {
    // A thousand distinct, non-repeating bytes.
    let value: String = (0..250).map(|index| format!("{index:03}-")).collect();
    let values = secrets(&[(REF, &value)]);
    let mut plan = bash_plan(&format!(
        "for i in $(seq 1 17); do printf '%s' \"{}\"; done",
        placeholder(REF)
    ));
    // Retained: 8192 + the 8 KiB margin = sixteen values and 384 bytes of
    // the seventeenth; the sixteen placeholders take far less than the cap.
    plan.max_stdout_bytes = 8192;
    let outcome = run(&plan, &values).await;
    let output = exec_output(&outcome);
    let (stdout, _, truncated) = streams(output);
    assert!(truncated);
    assert_eq!(stdout, placeholder(REF).repeat(16));
    assert!(!stdout.contains(&value[..32]));
}

/// Output that only read into the margin is the whole stream: a trailing
/// run that merely looks like the start of a value is kept.
#[cfg(unix)]
#[tokio::test]
async fn reading_into_the_margin_is_not_a_dropped_tail() {
    let value = "v".repeat(100) + "-secret";
    let values = secrets(&[(REF, &value)]);
    let mut plan = bash_plan(&format!(
        "printf '%s%s%s vvvv' \"{0}\" \"{0}\" \"{0}\"",
        placeholder(REF)
    ));
    plan.max_stdout_bytes = 100;
    let outcome = run(&plan, &values).await;
    let (stdout, _, truncated) = streams(exec_output(&outcome));
    // 326 bytes read, all retained: past the cap, so reported as truncated,
    // yet nothing was dropped and the trailing run is real output.
    assert!(truncated);
    assert_eq!(stdout, format!("{0}{0}{0} vvvv", placeholder(REF)));
}

/// PowerShell reads the value from `${env:…}`, whose braces end the name
/// even when a letter follows.
#[cfg(windows)]
#[tokio::test]
async fn powershell_expands_the_value_before_a_letter() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen.txt");
    let value = "pa ss\"$(whoami)'";
    let values = secrets(&[(REF, value)]);
    let script = format!(
        "Set-Content -LiteralPath '{}' -Value \"{}abc\" -NoNewline",
        seen.display(),
        placeholder(REF)
    );
    let plan = shell_plan(
        ExecShellKind::Powershell,
        "powershell",
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    );
    let outcome = run(&plan, &values).await;
    assert_eq!(exec_output(&outcome).exit_code, Some(0), "{outcome:?}");
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        format!("{value}abc")
    );
}

/// A value written in two pieces is still replaced whole: the first piece is
/// held until the rest arrives, and released as it is at EOF.
#[test]
fn a_value_split_across_reads_is_replaced_whole() {
    let values = secrets(&[(REF, "hunter2-secret")]);
    let mut held = Vec::new();
    let first = restore_streaming(&mut held, b"pw=hunter2-", &values, false);
    assert_eq!(first, b"pw=");
    assert_eq!(held, b"hunter2-");
    let second = restore_streaming(&mut held, b"secret done\n", &values, false);
    assert_eq!(
        String::from_utf8(second).unwrap(),
        format!("{} done\n", placeholder(REF))
    );
    assert!(held.is_empty());
    // A prefix that never completes is passed on at the end of the stream.
    let third = restore_streaming(&mut held, b"hunter", &values, false);
    assert!(third.is_empty());
    assert_eq!(restore_streaming(&mut held, b"", &values, true), b"hunter");
    // Without values nothing is held.
    assert_eq!(
        restore_streaming(&mut held, b"plain", &SecretValues::default(), false),
        b"plain"
    );
}

/// Whatever the stream, every split into two reads gives exactly what the
/// whole stream gives, and neither value shows: a short value that begins a
/// longer one, and a value that sits inside a longer one, are decided only
/// once the bytes that could complete the longer value have arrived.
#[test]
fn every_split_point_gives_the_whole_streams_replacement() {
    let short = "hunter2-short";
    let long = "hunter2-short-and-longer-secret";
    let inner = "short-and";
    let cases = [
        (
            secrets(&[(REF, short), (OTHER, long)]),
            format!("a {long} b {short} c\n"),
        ),
        (
            secrets(&[(REF, inner), (OTHER, long)]),
            format!("x {long} y {inner}\n"),
        ),
        (
            secrets(&[(REF, short), (OTHER, long)]),
            format!("end {long}"),
        ),
    ];
    for (values, stream) in cases {
        let bytes = stream.as_bytes();
        let whole = restore_placeholders(bytes.to_vec(), &values, false);
        let whole_text = String::from_utf8(whole.clone()).unwrap();
        for value in values.0.values() {
            assert!(!whole_text.contains(value.as_str()), "{whole_text}");
        }
        for split in 0..=bytes.len() {
            let mut held = Vec::new();
            let mut out = restore_streaming(&mut held, &bytes[..split], &values, false);
            let first = String::from_utf8_lossy(&out).into_owned();
            out.extend(restore_streaming(
                &mut held,
                &bytes[split..],
                &values,
                false,
            ));
            out.extend(restore_streaming(&mut held, b"", &values, true));
            assert_eq!(out, whole, "split at {split} of {stream:?}");
            // Nothing passed on before the rest arrived names a part of the
            // long value that the whole stream replaces.
            assert!(!first.contains("hunter2"), "split at {split}: {first:?}");
        }
    }
}

/// An incomplete capture that ends where a longer value could still go on
/// drops the undecided run, even when a shorter value completes inside it.
#[test]
fn an_incomplete_capture_drops_an_undecided_shorter_value() {
    let values = secrets(&[(REF, "inner"), (OTHER, "prefix-inner-suffix")]);
    let restored = String::from_utf8(restore_placeholders(
        b"ok prefix-inner".to_vec(),
        &values,
        true,
    ))
    .unwrap();
    assert_eq!(restored, "ok ");
}
