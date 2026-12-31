//! Worker-side execution of a sealed [`ExecPlan`].
//!
//! The daemon has already classified the command, matched a whitelist template,
//! rendered the argv, and obtained explicit user approval. The worker's only job
//! is to run `program` + `argv` **verbatim** inside the user session and report
//! the result. It never re-parses a command string, never spawns a shell to
//! interpret one, never reads stdin, and never elevates.
//!
//! Guard rails (security model §9):
//! - no stdin (`Stdio::null`) — non-interactive;
//! - argv executed directly (no `cmd /c` / `bash -c` wrapping);
//! - `timeout_ms` hard cap, killed on expiry;
//! - stdout / stderr read streaming and retained only up to `max_*_bytes` plus a
//!   small redaction margin (the excess is drained, so the cap bounds worker
//!   memory, not just the payload);
//! - output scrubbed by the redactor **before** the final cut to `max_*_bytes`
//!   (fail-closed), so raw secrets never cross the IPC boundary and a secret that
//!   straddles the cap is matched whole rather than leaking a truncated prefix.

use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use desk_agent_protocol::edge_exec::SecretValues;
use desk_agent_protocol::exec::{ExecIoMode, ExecPlan};
use desk_agent_protocol::native_diagnostic::{DiagnosticStage, NativeDiagnostic};
use desk_agent_protocol::{
    AgentError, AgentErrorKind, AgentOutcome, ExecOutput, ExecOutputStreams, OperationOutput,
};
use log::warn;
#[cfg(unix)]
#[path = "exec_exit_unix.rs"]
mod exit_platform;
#[cfg(windows)]
#[path = "exec_exit_windows.rs"]
mod exit_platform;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::agent_adapter::redaction::{Redactor, RegexRedactor};
use crate::worker::exec_containment::{Containment, ContainmentError};
use crate::worker::exec_output::{ExecOutputBuffer, OutputStream};
use crate::worker::exec_sandbox::ExecLaunch;
use desk_ipc_protocol::message::ExecSpawnReport;

/// Extra bytes read and retained past the payload cap so a secret that straddles
/// the cap boundary is still seen *in full* by the redactor before the final cut
/// — the fixed-length cloud-key patterns (`AKIA…`, `AIza…`) require the whole
/// token to match, so a prefix split at the cap would otherwise leak. Large
/// enough to also cover a typical PEM private-key block. Worker memory stays
/// bounded at `cap + REDACTION_MARGIN` per stream.
const REDACTION_MARGIN: usize = 8 * 1024;

#[cfg(test)]
/// Execute a sealed plan and return a receipt, including execution failures.
/// `ExecOutput::succeeded` distinguishes successful completion from a failed
/// receipt with retained output. Invalid input and redaction failure return Err.
///
/// stdout/stderr are read **streaming** with a hard per-stream cap so a runaway
/// command cannot balloon worker memory (only `max_*_bytes + REDACTION_MARGIN`
/// are ever retained; the rest is drained so the process still completes). The
/// retained text is scrubbed by the redactor and only then cut to `max_*_bytes`,
/// so a secret straddling the cap is matched whole — raw secrets never cross the
/// IPC boundary. Redaction is fail-closed: if the redactor errors, no output is
/// returned.
pub async fn execute_plan(plan: &ExecPlan) -> AgentOutcome {
    execute_plan_reporting(plan, |_| {}).await
}

/// A running execution's stop switch, held by whoever may need to stop it.
///
/// Cancelling reclaims the whole process tree rather than asking the command to
/// stop, so it works on a command that ignores signals or has stopped reading its
/// input. That is why there is no "this cannot be cancelled" answer: containment
/// does not need the command's cooperation.
#[derive(Clone, Debug)]
pub struct ExecCancel(watch::Sender<bool>);

impl ExecCancel {
    pub fn new() -> Self {
        Self(watch::channel(false).0)
    }

    /// Ask the execution to stop. Idempotent, and safe to call after it finished.
    ///
    /// Uses `send_replace` rather than `send` deliberately: `send` refuses to
    /// update the value while nothing is listening, which would silently discard a
    /// cancel issued in the gap between accepting an execution and it beginning to
    /// watch — the exact race the retained value is here to win.
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// A view for the execution itself to watch.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.0.subscribe()
    }
}

impl Default for ExecCancel {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve once cancellation has been requested, or never if it cannot be.
///
/// A cancel that arrived before the execution began waiting is not missed: the
/// channel retains its value, so the first check already observes it. If every
/// sender is dropped without a cancel, this waits for ever rather than resolving
/// — resolving would read as "cancelled" and kill a healthy command.
async fn cancellation_requested(cancel: Option<watch::Receiver<bool>>) {
    let Some(mut rx) = cancel else {
        std::future::pending::<()>().await;
        unreachable!()
    };
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// As [`execute_plan`], but calls `on_spawn` the moment the outcome of the spawn
/// itself is known — before the command has finished.
///
/// The daemon reserved this execution before handing it over, and until the spawn
/// is reported it cannot tell "still starting" from "started and then lost". That
/// ambiguity is why a crash in the gap has to be recorded as indeterminate; this
/// callback closes the gap and hands over the containment identity, which only
/// exists on Unix once there is a pid.
pub async fn execute_plan_reporting(
    plan: &ExecPlan,
    on_spawn: impl FnOnce(ExecSpawnReport),
) -> AgentOutcome {
    execute_plan_cancellable(
        plan,
        &SecretValues::default(),
        ExecLaunch::Unrestricted,
        on_spawn,
        None,
    )
    .await
}

/// As [`execute_plan_reporting`], but stoppable through `cancel`.
///
/// Cancelling reclaims the process tree exactly as a timeout does. The outcome is
/// [`AgentErrorKind::Cancelled`] rather than a success or a failure, because the
/// command did start: how much of its effect landed before it was stopped is not
/// something the host can know, and reporting either extreme would be a guess.
///
/// `secrets` holds the values of the owner secrets the script references; the
/// command receives them through its environment (see
/// [`crate::worker::exec_secrets`]) and its reported output carries their
/// placeholders instead.
///
/// `launch` says whether the command runs in the write sandbox. A sandboxed
/// command leads a new session (no controlling terminal) instead of only a
/// new process group, and its prepared restriction is kept until the process
/// tree was reclaimed. A refused launch never spawns.
pub(crate) async fn execute_plan_cancellable(
    plan: &ExecPlan,
    secrets: &SecretValues,
    launch: ExecLaunch,
    on_spawn: impl FnOnce(ExecSpawnReport),
    cancel: Option<watch::Receiver<bool>>,
) -> AgentOutcome {
    execute_plan_with_output(plan, secrets, launch, on_spawn, cancel, None).await
}

/// As [`execute_plan_cancellable`]; redacted live output goes to `output`
/// while the command runs (so `read_task_output` works for both explicit
/// background plans and foreground plans promoted to background after their
/// initial wait).
///
/// A background plan has no wall clock: it runs until its main process exits
/// or it is cancelled, and its output is read meanwhile rather than waited
/// for, since a descendant may hold the pipes open for ever. Either way the
/// rest of the process group is reclaimed and the remaining output drained
/// within a bound. A foreground plan still honors its deadline and returns
/// head-truncated output when it finishes.
pub(crate) async fn execute_plan_with_output(
    plan: &ExecPlan,
    secrets: &SecretValues,
    launch: ExecLaunch,
    on_spawn: impl FnOnce(ExecSpawnReport),
    cancel: Option<watch::Receiver<bool>>,
    output: Option<Arc<ExecOutputBuffer>>,
) -> AgentOutcome {
    if !matches!(plan.io_mode, ExecIoMode::NonInteractive) {
        on_spawn(ExecSpawnReport::Failed {
            reason: "interactive plans require the dedicated PTY executor".to_string(),
        });
        return AgentOutcome::Err(err(
            AgentErrorKind::InvalidInput,
            "interactive plans require the dedicated PTY executor".to_string(),
        ));
    }

    if cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
        on_spawn(ExecSpawnReport::Failed {
            reason: "Cancelled before process creation".into(),
        });
        return failed_start(
            false,
            err(
                AgentErrorKind::Cancelled,
                "Command cancelled before process creation".into(),
            ),
            NativeDiagnostic::new(
                DiagnosticStage::ProcessCreation,
                "spawn command",
                "application",
                None,
                "Cancelled before process creation",
            ),
        );
    }

    // Establish the container before the spawn. Failing here refuses the command:
    // an execution that cannot be reclaimed is precisely what containment exists
    // to prevent, so running it anyway would defeat the purpose.
    let mut containment = match Containment::prepare(&plan.execution_generation) {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "exec refused, no containment: template={} program={} error={e}",
                plan.template_id, plan.program,
            );
            on_spawn(ExecSpawnReport::Failed {
                reason: format!("the host cannot contain this command: {e}"),
            });
            return failed_start(
                false,
                err(
                    AgentErrorKind::Internal,
                    format!("Command was not started: containment preparation failed: {e}"),
                ),
                e.0,
            );
        }
    };

    let (launch, directory) = launch.split_directory();
    // A refused or terminal launch never starts.
    if matches!(
        launch,
        ExecLaunch::SandboxedTerminal { .. } | ExecLaunch::Refused(_)
    ) {
        let preparing = matches!(
            launch,
            ExecLaunch::Refused(crate::worker::exec_sandbox::SandboxError::Preparing)
        );
        let reason = match &launch {
            ExecLaunch::Refused(error) if preparing => error.to_string(),
            ExecLaunch::Refused(error) => format!("the command sandbox is unavailable: {error}"),
            _ => "a terminal launch requires the dedicated PTY executor".to_owned(),
        };
        on_spawn(ExecSpawnReport::Failed {
            reason: reason.clone(),
        });
        // A write root still being prepared is transient and nothing ran
        // (plan 6.5.3): retryable `HostAtCapacity`, not "unsupported", so the
        // model retries instead of switching the sandbox off.
        let mut failure = err(
            if preparing {
                AgentErrorKind::HostAtCapacity
            } else {
                AgentErrorKind::UnsupportedCapability
            },
            format!("Command was not started: {reason}"),
        );
        failure.retryable = preparing;
        return failed_start(
            false,
            failure,
            NativeDiagnostic::new(
                DiagnosticStage::Environment,
                "prepare command sandbox",
                if preparing {
                    "exec_sandbox_preparing"
                } else {
                    "exec_sandbox"
                },
                None,
                &reason,
            ),
        );
    }

    let not_started = |e: std::io::Error, on_spawn: &mut dyn FnMut(ExecSpawnReport)| {
        // Preserve the OS error in both the local log and the receipt.
        warn!(
            "exec spawn failed: template={} program={} error={e}",
            plan.template_id, plan.program,
        );
        on_spawn(ExecSpawnReport::Failed {
            reason: format!("failed to start command: {e}"),
        });
        failed_start(
            false,
            err(
                AgentErrorKind::Internal,
                format!("Command was not started: {e}"),
            ),
            NativeDiagnostic::from_io(DiagnosticStage::ProcessCreation, "spawn command", &e),
        )
    };
    let mut on_spawn = Some(on_spawn);
    let mut report = |r: ExecSpawnReport| {
        if let Some(f) = on_spawn.take() {
            f(r)
        }
    };

    let secret_launch = crate::worker::exec_secrets::render(plan, secrets);
    let started = Instant::now();
    // A sandboxed Windows command whose launcher did not confirm the start
    // may still have run (plan 6.5.3): reported as started, with this cause.
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut start_problem: Option<String> = None;
    let mut child = match &launch {
        #[cfg(windows)]
        ExecLaunch::Sandboxed(prepared) => {
            let Some(job) = containment.windows_job() else {
                return not_started(
                    std::io::Error::other("the execution has no job object"),
                    &mut report,
                );
            };
            let mut parts = prepared.windows_launch();
            parts.add_environment(&secret_launch.environment);
            let job = job.0 as usize;
            let mut sealed = plan.clone();
            sealed.argv = secret_launch.argv.clone();
            let cwd = match directory.as_ref() {
                Some(dir) => match dir.path.to_str() {
                    Some(path) => Some(path.to_owned()),
                    None => {
                        return not_started(
                            std::io::Error::other("invalid working directory"),
                            &mut report,
                        );
                    }
                },
                None => plan.cwd.clone(),
            };
            match tokio::task::spawn_blocking(move || {
                crate::worker::exec_sandbox::spawn_windows(parts, &sealed, job, cwd)
            })
            .await
            {
                Ok(crate::worker::exec_sandbox::SpawnOutcome::Started { child, problem }) => {
                    start_problem = problem;
                    SpawnedChild::InJob(*child)
                }
                Ok(crate::worker::exec_sandbox::SpawnOutcome::NotStarted(e)) => {
                    return not_started(e, &mut report);
                }
                Err(join) => return not_started(std::io::Error::other(join), &mut report),
            }
        }
        _ => {
            let mut cmd = match &launch {
                #[cfg(not(windows))]
                ExecLaunch::Sandboxed(prepared) => {
                    #[cfg_attr(
                        not(any(target_os = "linux", target_os = "macos")),
                        allow(unused_mut)
                    )]
                    let mut cmd = prepared.pipe_command(&plan.program, &secret_launch.argv);
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    containment.apply_new_session(&mut cmd);
                    cmd
                }
                _ => {
                    let mut cmd = Command::new(&plan.program);
                    cmd.args(&secret_launch.argv);
                    containment.apply(&mut cmd);
                    cmd
                }
            };
            cmd.envs(
                secret_launch
                    .environment
                    .iter()
                    .map(|(name, value)| (name, value)),
            );
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(directory) = &directory {
                #[cfg(unix)]
                {
                    use std::os::fd::AsRawFd;
                    let fd = directory._handle.as_raw_fd();
                    // The launch owns the file until spawn returns. fchdir is async-signal-safe.
                    unsafe {
                        cmd.pre_exec(move || {
                            if libc::fchdir(fd) == 0 {
                                Ok(())
                            } else {
                                Err(std::io::Error::last_os_error())
                            }
                        });
                    }
                }
                #[cfg(windows)]
                cmd.current_dir(&directory.path);
            } else if let Some(cwd) = &plan.cwd {
                cmd.current_dir(cwd);
            }
            // Windows: created in the job, so it cannot escape before joining.
            #[cfg(windows)]
            let spawned = containment.spawn_in_job(cmd.as_std_mut()).map(|child| {
                SpawnedChild::InJob(crate::worker::exec_sandbox::SandboxedChild::from_std(child))
            });
            #[cfg(not(windows))]
            let spawned = cmd.spawn().map(SpawnedChild::Tokio);
            match spawned {
                Ok(child) => child,
                Err(e) => return not_started(e, &mut report),
            }
        }
    };

    // The child exists but nothing yet ties its descendants to us. Until this
    // succeeds the tree is unreclaimable, so a failure kills the child outright
    // rather than letting it run loose. A Windows command was created inside
    // the job.
    let adoption_error = match &child {
        #[cfg(not(windows))]
        SpawnedChild::Tokio(tokio_child) => containment.adopt(tokio_child).err(),
        #[cfg(windows)]
        SpawnedChild::InJob(_) => None,
    };
    if adoption_error.is_some() {
        // Stop immediately, but still drain already captured output below.
        let _ = child.start_kill();
    }

    report(ExecSpawnReport::Started {
        containment_identity: containment.identity().map(str::to_string),
    });

    if plan.run_mode.is_background() {
        let output = output.unwrap_or_else(|| Arc::new(ExecOutputBuffer::new(secrets.clone())));
        return run_background(
            plan,
            Running {
                child,
                containment,
                adoption_error,
                start_problem,
                sandboxed: launch.is_sandboxed(),
                started,
            },
            cancel,
            &output,
        )
        .await;
    }

    let live_out = output.as_deref();
    let mut stdout_pipe = child.take_stdout();
    let mut stderr_pipe = child.take_stderr();
    let out_cap = plan.max_stdout_bytes as usize;
    let err_cap = plan.max_stderr_bytes as usize;

    let timeout = Duration::from_millis(plan.timeout_ms as u64);
    let mut out_capture = Capture::default();
    let mut err_capture = Capture::default();
    // Buffers live outside the cancelled future, so timeout cannot erase bytes.
    let run = async {
        tokio::join!(
            read_into(
                &mut stdout_pipe,
                out_cap,
                &mut out_capture,
                live_out.map(|buf| (buf, OutputStream::Stdout)),
            ),
            read_into(
                &mut stderr_pipe,
                err_cap,
                &mut err_capture,
                live_out.map(|buf| (buf, OutputStream::Stderr)),
            )
        );
        child.wait().await
    };
    let raced = tokio::select! {
        result = tokio::time::timeout(timeout, run) => Some(result),
        _ = cancellation_requested(cancel) => None,
    };
    let mut diagnostics = Vec::new();
    let (mut status, mut failure) = match raced {
        Some(Ok(Ok(status))) => (Some(status), None),
        Some(Ok(Err(e))) => {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessWait,
                "wait command",
                &e,
            ));
            (
                None,
                Some(err(
                    AgentErrorKind::Internal,
                    format!("Command started but waiting for exit failed: {e}"),
                )),
            )
        }
        Some(Err(_)) => (
            None,
            Some(err(
                AgentErrorKind::Timeout,
                format!(
                    "Command started and exceeded its {} ms deadline",
                    plan.timeout_ms
                ),
            )),
        ),
        None => (
            None,
            Some(err(
                AgentErrorKind::Cancelled,
                "Command started and was cancelled".into(),
            )),
        ),
    };
    if let Some(error) = adoption_error {
        failure = Some(err(
            AgentErrorKind::Internal,
            format!("Command started but could not be contained: {error}"),
        ));
        diagnostics.insert(0, error.0);
    }
    if let Some(problem) = start_problem {
        if failure.is_none() {
            failure = Some(err(
                AgentErrorKind::Internal,
                format!("Command may have started, but its sandbox launcher failed: {problem}"),
            ));
        }
        diagnostics.push(NativeDiagnostic::new(
            DiagnosticStage::ProcessCreation,
            "start sandboxed command",
            "exec_sandbox",
            None,
            &problem,
        ));
    }
    if let Err(diagnostic) = containment.reclaim() {
        if failure.is_none() {
            failure = Some(err(
                AgentErrorKind::Internal,
                "Command process-tree cleanup failed".into(),
            ));
        }
        diagnostics.push(diagnostic);
    }
    if status.is_none() {
        if let Err(error) = child.start_kill() {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessCleanup,
                "kill command child",
                &error,
            ));
        }
        match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
            Ok(Ok(observed)) => status = Some(observed),
            Ok(Err(error)) => diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessWait,
                "reap command child",
                &error,
            )),
            Err(_) => diagnostics.push(NativeDiagnostic::new(
                DiagnosticStage::ProcessCleanup,
                "reap command child",
                "application",
                None,
                "Child exit could not be confirmed within the cleanup deadline",
            )),
        }
        let drain = async {
            tokio::join!(
                read_into(
                    &mut stdout_pipe,
                    out_cap,
                    &mut out_capture,
                    live_out.map(|buf| (buf, OutputStream::Stdout)),
                ),
                read_into(
                    &mut stderr_pipe,
                    err_cap,
                    &mut err_capture,
                    live_out.map(|buf| (buf, OutputStream::Stderr)),
                )
            );
        };
        let _ = tokio::time::timeout(Duration::from_millis(250), drain).await;
    }
    for (name, capture) in [("stdout", &out_capture), ("stderr", &err_capture)] {
        if let Some(e) = &capture.error {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::OutputRead,
                name,
                e,
            ));
        }
        if !capture.eof {
            if failure.is_none() {
                failure = Some(err(
                    AgentErrorKind::Internal,
                    format!("Command output is incomplete: {name} did not reach EOF"),
                ));
            }
            if capture.error.is_none() {
                diagnostics.push(NativeDiagnostic::new(
                    DiagnosticStage::OutputRead,
                    name,
                    "application",
                    None,
                    "Output collection ended before EOF",
                ));
            }
        }
    }
    let termination_signal = status.as_ref().and_then(exit_platform::signal);
    if failure.is_none() && status.as_ref().is_some_and(|s| !s.success()) {
        failure = Some(err(
            AgentErrorKind::Internal,
            match (status.as_ref().and_then(|s| s.code()), termination_signal) {
                (Some(code), _) => format!(
                    "Command exited with nonzero status {code}; inspect retained stdout/stderr"
                ),
                (_, Some(signal)) => {
                    format!("Command terminated by signal {signal}; inspect retained stdout/stderr")
                }
                _ => "Command terminated without an exit code".into(),
            },
        ));
    }
    let stdout_overflowed = out_capture.total > out_cap || !out_capture.eof;
    let stderr_overflowed = err_capture.total > err_cap || !err_capture.eof;
    // Owner secret values go back to their placeholders on the raw bytes,
    // before the lossy text conversion, the redactor and the final cut. Only a
    // capture that really lost bytes (or never reached EOF) may end in a cut
    // value; one that merely read into the margin holds the whole stream.
    let out_incomplete = out_capture.dropped_bytes() || !out_capture.eof;
    let err_incomplete = err_capture.dropped_bytes() || !err_capture.eof;
    let out_bytes = crate::worker::exec_secrets::restore_placeholders(
        out_capture.bytes,
        secrets,
        out_incomplete,
    );
    let err_bytes = crate::worker::exec_secrets::restore_placeholders(
        err_capture.bytes,
        secrets,
        err_incomplete,
    );

    let duration_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;

    // Scrub the retained text (cap + margin) *before* the final cut to the cap,
    // so a secret straddling the cap is matched whole rather than leaking a
    // truncated prefix. Fail-closed: a redactor error withholds all output.
    let redactor = RegexRedactor::new();
    let stdout = match redactor.redact(&String::from_utf8_lossy(&out_bytes)) {
        Ok(r) => r,
        Err(_) => return AgentOutcome::Err(redaction_failed()),
    };
    let stderr = match redactor.redact(&String::from_utf8_lossy(&err_bytes)) {
        Ok(r) => r,
        Err(_) => return AgentOutcome::Err(redaction_failed()),
    };
    let mut redactions = stdout.kinds;
    redactions.extend(stderr.kinds);

    let (stdout_text, stdout_truncated) = finalize(stdout.text, out_cap, stdout_overflowed);
    let (stderr_text, stderr_truncated) = finalize(stderr.text, err_cap, stderr_overflowed);
    let exit_code = status.as_ref().and_then(|s| s.code());
    if launch.is_sandboxed() && failure.is_some() {
        if let Some(hint) =
            crate::worker::exec_sandbox::unavailable_program_hint(exit_code, &stderr_text)
        {
            diagnostics.push(hint);
        }
        if let Some(hint) = crate::worker::exec_sandbox::empty_write_roots_hint(plan) {
            diagnostics.push(hint);
        }
    }

    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started: true,
        termination_signal,
        failure,
        diagnostics,
        exit_code,
        streams: ExecOutputStreams::Split {
            stdout: stdout_text,
            stderr: stderr_text,
            stdout_truncated,
            stderr_truncated,
            stdout_total_bytes: out_capture.total as u64,
            stderr_total_bytes: err_capture.total as u64,
        },
        duration_ms,
        redactions,
        file_changes: None,
    }))
}

/// A spawned execution and what its start left to settle.
struct Running {
    child: SpawnedChild,
    containment: Containment,
    adoption_error: Option<ContainmentError>,
    start_problem: Option<String>,
    sandboxed: bool,
    started: Instant,
}

/// How reading one stream ended.
#[derive(Default)]
struct Pumped {
    eof: bool,
    error: Option<std::io::Error>,
}

/// Read a pipe into `output` until EOF or a read error. How it ended is
/// written to `end`, outside the future, so a stream that reached EOF keeps
/// that even when the other one is still read at the drain deadline.
async fn pump<R: AsyncRead + Unpin>(
    reader: &mut Option<R>,
    output: &ExecOutputBuffer,
    stream: OutputStream,
    end: &mut Pumped,
) {
    let Some(reader) = reader.as_mut() else {
        end.eof = true;
        return;
    };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                end.eof = true;
                return;
            }
            Ok(n) => output.push(stream, &chunk[..n]),
            Err(error) => {
                end.error = Some(error);
                return;
            }
        }
    }
}

/// The background run of a spawned plan (see [`execute_plan_with_output`]).
async fn run_background(
    plan: &ExecPlan,
    running: Running,
    cancel: Option<watch::Receiver<bool>>,
    output: &ExecOutputBuffer,
) -> AgentOutcome {
    let Running {
        mut child,
        mut containment,
        adoption_error,
        start_problem,
        sandboxed,
        started,
    } = running;
    let mut stdout_pipe = child.take_stdout();
    let mut stderr_pipe = child.take_stderr();
    let mut out_end = Pumped::default();
    let mut err_end = Pumped::default();
    let mut pumping = Box::pin(async {
        tokio::join!(
            pump(&mut stdout_pipe, output, OutputStream::Stdout, &mut out_end),
            pump(&mut stderr_pipe, output, OutputStream::Stderr, &mut err_end)
        );
    });
    let cancelled = cancellation_requested(cancel);
    tokio::pin!(cancelled);
    let mut pumped = false;
    // The main process's exit and a cancel race while both streams are read.
    let exit = loop {
        tokio::select! {
            status = child.wait() => break Some(status),
            _ = &mut cancelled => break None,
            () = &mut pumping, if !pumped => pumped = true,
        }
    };
    let mut diagnostics = Vec::new();
    let (mut status, mut failure) = match exit {
        Some(Ok(status)) => (Some(status), None),
        Some(Err(e)) => {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessWait,
                "wait command",
                &e,
            ));
            (
                None,
                Some(err(
                    AgentErrorKind::Internal,
                    format!("Command started but waiting for exit failed: {e}"),
                )),
            )
        }
        None => (
            None,
            Some(err(
                AgentErrorKind::Cancelled,
                "Command started and was cancelled".into(),
            )),
        ),
    };
    if let Some(error) = adoption_error {
        failure = Some(err(
            AgentErrorKind::Internal,
            format!("Command started but could not be contained: {error}"),
        ));
        diagnostics.insert(0, error.0);
    }
    if let Some(problem) = start_problem {
        if failure.is_none() {
            failure = Some(err(
                AgentErrorKind::Internal,
                format!("Command may have started, but its sandbox launcher failed: {problem}"),
            ));
        }
        diagnostics.push(NativeDiagnostic::new(
            DiagnosticStage::ProcessCreation,
            "start sandboxed command",
            "exec_sandbox",
            None,
            &problem,
        ));
    }
    // What the main process left behind goes with it.
    if let Err(diagnostic) = containment.reclaim() {
        if failure.is_none() {
            failure = Some(err(
                AgentErrorKind::Internal,
                "Command process-tree cleanup failed".into(),
            ));
        }
        diagnostics.push(diagnostic);
    }
    if status.is_none() {
        if let Err(error) = child.start_kill() {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessCleanup,
                "kill command child",
                &error,
            ));
        }
        match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
            Ok(Ok(observed)) => status = Some(observed),
            Ok(Err(error)) => diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::ProcessWait,
                "reap command child",
                &error,
            )),
            Err(_) => diagnostics.push(NativeDiagnostic::new(
                DiagnosticStage::ProcessCleanup,
                "reap command child",
                "application",
                None,
                "Child exit could not be confirmed within the cleanup deadline",
            )),
        }
    }
    // The writers are gone now, so the rest of the output drains promptly.
    if !pumped {
        let _ = tokio::time::timeout(Duration::from_millis(250), &mut pumping).await;
    }
    drop(pumping);
    output.finish(OutputStream::Stdout, out_end.eof);
    output.finish(OutputStream::Stderr, err_end.eof);
    for (name, end) in [("stdout", &out_end), ("stderr", &err_end)] {
        if let Some(e) = &end.error {
            diagnostics.push(NativeDiagnostic::from_io(
                DiagnosticStage::OutputRead,
                name,
                e,
            ));
        }
        if !end.eof {
            if failure.is_none() {
                failure = Some(err(
                    AgentErrorKind::Internal,
                    format!("Command output is incomplete: {name} did not reach EOF"),
                ));
            }
            if end.error.is_none() {
                diagnostics.push(NativeDiagnostic::new(
                    DiagnosticStage::OutputRead,
                    name,
                    "application",
                    None,
                    "Output collection ended before EOF",
                ));
            }
        }
    }
    let termination_signal = status.as_ref().and_then(exit_platform::signal);
    if failure.is_none() && status.as_ref().is_some_and(|s| !s.success()) {
        failure = Some(err(
            AgentErrorKind::Internal,
            match (status.as_ref().and_then(|s| s.code()), termination_signal) {
                (Some(code), _) => format!(
                    "Command exited with nonzero status {code}; inspect retained stdout/stderr"
                ),
                (_, Some(signal)) => {
                    format!("Command terminated by signal {signal}; inspect retained stdout/stderr")
                }
                _ => "Command terminated without an exit code".into(),
            },
        ));
    }
    let stdout = output.tail(plan.max_stdout_bytes as usize);
    let stderr = output.tail(plan.max_stderr_bytes as usize);
    let exit_code = status.as_ref().and_then(|s| s.code());
    if sandboxed && failure.is_some() {
        if let Some(hint) =
            crate::worker::exec_sandbox::unavailable_program_hint(exit_code, &stderr.stderr)
        {
            diagnostics.push(hint);
        }
        if let Some(hint) = crate::worker::exec_sandbox::empty_write_roots_hint(plan) {
            diagnostics.push(hint);
        }
    }
    let mut redactions = crate::worker::exec_output::placeholder_kinds(&stdout.stdout);
    redactions.extend(crate::worker::exec_output::placeholder_kinds(
        &stderr.stderr,
    ));
    log::info!(
        "background exec {} ended: {} secrets redacted over its run",
        plan.execution_generation,
        output.redaction_hits()
    );
    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started: true,
        termination_signal,
        failure,
        diagnostics,
        exit_code,
        streams: ExecOutputStreams::Split {
            stdout: stdout.stdout,
            stderr: stderr.stderr,
            stdout_truncated: stdout.stdout_truncated,
            stderr_truncated: stderr.stderr_truncated,
            stdout_total_bytes: stdout.stdout_total_bytes,
            stderr_total_bytes: stderr.stderr_total_bytes,
        },
        duration_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
        redactions,
        file_changes: None,
    }))
}

type OutputPipe = Box<dyn AsyncRead + Unpin + Send>;

/// The spawned process: a tokio child, or on Windows a process created inside
/// its job (a sandboxed command's launcher, whose exit status is the
/// command's, or a non-sandboxed command itself).
enum SpawnedChild {
    #[cfg(not(windows))]
    Tokio(tokio::process::Child),
    #[cfg(windows)]
    InJob(crate::worker::exec_sandbox::SandboxedChild),
}

impl SpawnedChild {
    fn start_kill(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(not(windows))]
            Self::Tokio(child) => child.start_kill(),
            #[cfg(windows)]
            Self::InJob(child) => child.start_kill(),
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            #[cfg(not(windows))]
            Self::Tokio(child) => child.wait().await,
            #[cfg(windows)]
            Self::InJob(child) => child.wait().await,
        }
    }

    fn take_stdout(&mut self) -> Option<OutputPipe> {
        match self {
            #[cfg(not(windows))]
            Self::Tokio(child) => child.stdout.take().map(|p| Box::new(p) as OutputPipe),
            #[cfg(windows)]
            Self::InJob(child) => child.stdout.take().map(|p| Box::new(p) as OutputPipe),
        }
    }

    fn take_stderr(&mut self) -> Option<OutputPipe> {
        match self {
            #[cfg(not(windows))]
            Self::Tokio(child) => child.stderr.take().map(|p| Box::new(p) as OutputPipe),
            #[cfg(windows)]
            Self::InJob(child) => child.stderr.take().map(|p| Box::new(p) as OutputPipe),
        }
    }
}

fn failed_start(started: bool, failure: AgentError, diagnostic: NativeDiagnostic) -> AgentOutcome {
    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started,
        exit_code: None,
        termination_signal: None,
        failure: Some(failure),
        diagnostics: vec![diagnostic],
        streams: ExecOutputStreams::Split {
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: started,
            stderr_truncated: started,
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
        },
        duration_ms: 0,
        redactions: vec![],
        file_changes: None,
    }))
}

/// Read a pipe streaming, retaining at most `cap + REDACTION_MARGIN` bytes (the
/// rest is drained so the process does not block on a full pipe). The margin is
/// kept so the redactor can match a secret that straddles the payload cap; the
/// caller redacts the retained text and then cuts it back to `cap`. Returns the
/// retained bytes and whether the process produced **more than `cap`** bytes
/// (i.e. the payload will be truncated). Reading a `None` pipe yields empty.
#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    total: usize,
    eof: bool,
    error: Option<std::io::Error>,
}

impl Capture {
    /// Whether the stream produced more than was retained.
    fn dropped_bytes(&self) -> bool {
        self.total > self.bytes.len()
    }
}
async fn read_into<R: AsyncRead + Unpin>(
    reader: &mut Option<R>,
    cap: usize,
    capture: &mut Capture,
    live: Option<(&ExecOutputBuffer, OutputStream)>,
) {
    if capture.eof || capture.error.is_some() {
        return;
    }
    let Some(reader) = reader.as_mut() else {
        capture.eof = true;
        if let Some((buffer, stream)) = live {
            buffer.finish(stream, true);
        }
        return;
    };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                capture.eof = true;
                if let Some((buffer, stream)) = live {
                    buffer.finish(stream, true);
                }
                return;
            }
            Ok(n) => {
                if let Some((buffer, stream)) = live {
                    buffer.push(stream, &chunk[..n]);
                }
                capture.total = capture.total.saturating_add(n);
                let take = cap
                    .saturating_add(REDACTION_MARGIN)
                    .saturating_sub(capture.bytes.len())
                    .min(n);
                capture.bytes.extend_from_slice(&chunk[..take]);
            }
            Err(e) => {
                capture.error = Some(e);
                return;
            }
        }
    }
}
/// Cut already-redacted text back to the payload `cap` and report truncation.
///
/// The redactor has already run over the retained text (cap + margin), so every
/// bounded secret is gone. If the output still exceeds the cap we cut to a char
/// boundary and, because a cut can land mid-run, drop the trailing unterminated
/// run back to the last whitespace — this removes any partial token the cut
/// would otherwise expose (a single run longer than `cap + REDACTION_MARGIN`,
/// e.g. an oversized PEM block, is the residual edge).
fn finalize(text: String, cap: usize, overflowed: bool) -> (String, bool) {
    if text.len() <= cap && !overflowed {
        return (text, false);
    }
    let mut end = cap.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    if end < text.len()
        && let Some(pos) = out.rfind(char::is_whitespace)
    {
        out.truncate(pos);
    }
    (out, true)
}

fn redaction_failed() -> AgentError {
    err(
        AgentErrorKind::RedactionFailed,
        "command output withheld: redaction failed".to_string(),
    )
}

fn err(kind: AgentErrorKind, message: String) -> AgentError {
    AgentError {
        kind,
        message,
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::RiskLevel;
    use desk_agent_protocol::exec::ExecShellKind;

    /// A successful spawn is reported before the command finishes, carrying the
    /// containment identity the daemon needs to reclaim the tree if it later loses
    /// track of it.
    #[tokio::test]
    async fn a_successful_spawn_is_reported_with_its_containment_identity() {
        let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = reports.clone();
        let outcome = execute_plan_reporting(&plan("echo hi", 5_000, 4096), move |r| {
            sink.lock().unwrap().push(r)
        })
        .await;
        assert!(matches!(outcome, AgentOutcome::Ok(_)), "{outcome:?}");

        let reports = reports.lock().unwrap();
        assert_eq!(reports.len(), 1, "exactly one spawn report per execution");
        match &reports[0] {
            ExecSpawnReport::Started {
                containment_identity,
            } => {
                #[cfg(unix)]
                assert!(
                    containment_identity
                        .as_deref()
                        .is_some_and(|id| id.starts_with("pgid:")),
                    "expected a process-group identity, got {containment_identity:?}"
                );
                #[cfg(not(unix))]
                let _ = containment_identity;
            }
            other => panic!("expected Started, got {other:?}"),
        }
    }

    /// A command that never starts is reported as a failed spawn, not as an unknown
    /// outcome — the caller can safely retry this one, and only this one.
    #[tokio::test]
    async fn a_failed_spawn_is_reported_as_such() {
        let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = reports.clone();
        let mut p = plan("irrelevant", 5_000, 4096);
        p.program = "definitely-not-a-real-program-xyz".into();
        p.argv.clear();

        let outcome = execute_plan_reporting(&p, move |r| sink.lock().unwrap().push(r)).await;
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if !o.started && o.failure.is_some()),
            "{outcome:?}"
        );

        let reports = reports.lock().unwrap();
        assert!(
            matches!(reports.as_slice(), [ExecSpawnReport::Failed { .. }]),
            "expected a single Failed report, got {reports:?}"
        );
    }

    /// The point of containment: a command that backgrounds a helper and then
    /// hangs must not leave that helper running once the command is reclaimed.
    /// Killing only the direct child — the behaviour before containment — left the
    /// descendant alive past the deadline it was supposed to be bounded by.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_command_takes_its_descendants_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant-alive");
        let marker_path = marker.to_string_lossy().to_string();

        // A grandchild that outlives its parent: it keeps re-creating the marker
        // long past the command's own timeout, so a surviving process is visible
        // as a marker that reappears after the command was reclaimed.
        let outcome = execute_plan(&plan(
            &format!("(while true; do touch '{marker_path}'; sleep 0.05; done) & sleep 30"),
            300,
            4096,
        ))
        .await;
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Timeout)),
            "expected a timeout, got {outcome:?}"
        );

        assert_no_survivor(&marker, "a descendant outlived the reclaimed command").await;
    }

    /// PowerShell arguments running `script`, encoded so no quoting rule of
    /// cmd or the command line gets in the way.
    #[cfg(windows)]
    pub(crate) fn powershell_encoded(script: &str) -> Vec<String> {
        use base64::Engine;
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-EncodedCommand".into(),
            base64::engine::general_purpose::STANDARD.encode(utf16),
        ]
    }

    /// A command that starts a detached grandchild (re-creating `marker`) and
    /// then hangs.
    #[cfg(windows)]
    pub(crate) fn windows_descendant_plan(marker: &std::path::Path, timeout_ms: u32) -> ExecPlan {
        let marker = marker.display().to_string().replace('\'', "''");
        let loop_script = format!(
            "while ($true) {{ Set-Content -LiteralPath '{marker}' -Value x; Start-Sleep -Milliseconds 50 }}"
        );
        let child_args = powershell_encoded(&loop_script).join("','");
        let script = format!(
            "Start-Process -WindowStyle Hidden powershell.exe -ArgumentList '{child_args}'; Start-Sleep -Seconds 60"
        );
        let mut p = plan("", timeout_ms, 4096);
        p.program = "powershell.exe".into();
        p.argv = powershell_encoded(&script);
        p
    }

    /// Windows: the job object reclaims a detached grandchild when the command
    /// times out (`exec_containment.rs` "Verification status").
    #[cfg(windows)]
    #[tokio::test]
    async fn a_timed_out_command_takes_its_descendants_with_it_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant-alive");
        let outcome = execute_plan(&windows_descendant_plan(&marker, 8_000)).await;
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Timeout)),
            "expected a timeout, got {outcome:?}"
        );
        assert!(
            marker.exists(),
            "the grandchild never ran, so the test proves nothing"
        );
        // TerminateJobObject returns before the processes are gone; a write
        // already in flight may still land, so let it settle before clearing.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(
            !marker.exists(),
            "a descendant outlived the reclaimed command"
        );
    }

    /// Windows: a command started in its job that immediately starts a
    /// detached descendant loses it to a cancel, foreground or background.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_cancel_reclaims_an_immediate_descendant_on_windows() {
        for run_mode in [
            desk_agent_protocol::exec::ExecRunMode::Foreground,
            desk_agent_protocol::exec::ExecRunMode::Background,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("descendant-alive");
            let mut p = windows_descendant_plan(&marker, 60_000);
            p.run_mode = run_mode;
            let cancel = ExecCancel::new();
            let watcher = cancel.subscribe();
            let observed = marker.clone();
            tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !observed.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                cancel.cancel();
            });
            let outcome = execute_plan_cancellable(
                &p,
                &SecretValues::default(),
                ExecLaunch::Unrestricted,
                |_| {},
                Some(watcher),
            )
            .await;
            assert!(
                matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Cancelled)),
                "{run_mode:?}: expected a cancellation, got {outcome:?}"
            );
            assert!(marker.exists(), "{run_mode:?}: the descendant never ran");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = std::fs::remove_file(&marker);
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            assert!(
                !marker.exists(),
                "{run_mode:?}: a descendant outlived the cancel"
            );
        }
    }

    /// Cancelling a long-running command stops it well before its own deadline
    /// and reclaims its descendants, exactly as a timeout does.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_command_takes_its_descendants_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant-alive");
        let marker_path = marker.to_string_lossy().to_string();

        let cancel = ExecCancel::new();
        let watcher = cancel.subscribe();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });

        let started = Instant::now();
        // A 30-second command with a 30-second budget: only the cancel can end it
        // this quickly, so a fast return cannot be a timeout in disguise.
        let outcome = execute_plan_cancellable(
            &plan(
                &format!("(while true; do touch '{marker_path}'; sleep 0.05; done) & sleep 30"),
                30_000,
                4096,
            ),
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(watcher),
        )
        .await;

        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Cancelled)),
            "expected a cancellation, got {outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the cancel did not take effect promptly"
        );

        let _ = std::fs::remove_file(&marker);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !marker.exists(),
            "a descendant outlived the cancelled command"
        );
    }

    /// A cancel that arrives before the command starts waiting is not lost — the
    /// switch retains its state, so the race between requesting a stop and
    /// beginning to watch for one has no losing side.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancel_requested_up_front_is_not_missed() {
        let cancel = ExecCancel::new();
        cancel.cancel();
        let outcome = execute_plan_cancellable(
            &plan("sleep 30", 30_000, 4096),
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(cancel.subscribe()),
        )
        .await;
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Cancelled)),
            "expected a cancellation, got {outcome:?}"
        );
    }

    /// Windows uses a job object rather than a Unix process group. Exercise the
    /// actual PowerShell shape produced for free-form commands so a delivered
    /// cancel cannot silently wait for the command's natural completion.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_cancelled_powershell_command_returns_promptly() {
        let cancel = ExecCancel::new();
        let watcher = cancel.subscribe();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });

        let mut p = plan("irrelevant", 30_000, 4096);
        p.program = "powershell.exe".into();
        p.argv = vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            "Start-Sleep -Seconds 30".into(),
        ];
        p.shell = ExecShellKind::Powershell;

        let started = Instant::now();
        let outcome = execute_plan_cancellable(
            &p,
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(watcher),
        )
        .await;
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Cancelled)),
            "expected a cancellation, got {outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the Windows job did not stop promptly"
        );
    }

    /// Dropping every stop switch is not a cancellation. A command whose canceller
    /// went away must run to its own conclusion rather than being killed by the
    /// disappearance of something that never asked for anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn losing_the_stop_switch_does_not_stop_the_command() {
        let cancel = ExecCancel::new();
        let watcher = cancel.subscribe();
        drop(cancel);
        let outcome = execute_plan_cancellable(
            &plan("echo hi", 5_000, 4096),
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(watcher),
        )
        .await;
        assert!(matches!(outcome, AgentOutcome::Ok(_)), "{outcome:?}");
    }

    /// A command that exits on its own is reclaimed too, so a helper it left
    /// behind does not survive the call.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_completed_command_does_not_leak_a_background_helper() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("helper-alive");
        let marker_path = marker.to_string_lossy().to_string();

        // The helper's own output is redirected away: a background process that
        // keeps the inherited stdout pipe open holds the executor's reader until
        // the timeout, so the command would not "complete" at all.
        let outcome = execute_plan(&plan(
            &format!(
                "(while true; do touch '{marker_path}'; sleep 0.05; done) >/dev/null 2>&1 & echo started"
            ),
            5_000,
            4096,
        ))
        .await;
        assert!(matches!(outcome, AgentOutcome::Ok(_)), "{outcome:?}");

        assert_no_survivor(&marker, "a background helper outlived the command").await;
    }

    #[cfg(unix)]
    fn background_plan(snippet: &str) -> ExecPlan {
        let mut p = plan(snippet, 1_000, 4096);
        p.run_mode = desk_agent_protocol::exec::ExecRunMode::Background;
        p
    }

    /// A background plan is not bound by its timeout: a command outliving
    /// the one-second foreground limit still finishes normally.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_command_outlives_the_foreground_timeout() {
        let outcome = execute_plan(&background_plan("sleep 2; echo done")).await;
        let output = exec_output(outcome);
        assert!(output.failure.is_none(), "{output:?}");
        let (stdout, _, _, _) = split_output(&output);
        assert_eq!(stdout, "done\n");
    }

    /// The main process exits while an ordinary descendant still holds its
    /// stdout: the execution settles at the exit, the descendant is reclaimed
    /// with the group, and the output read so far is kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_exit_settles_although_a_descendant_holds_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("descendant-alive");
        let marker_path = marker.to_string_lossy().to_string();
        let started = Instant::now();
        let outcome = execute_plan(&background_plan(&format!(
            "(while true; do touch '{marker_path}'; sleep 0.05; done) & echo started; sleep 0.3"
        )))
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the execution waited for the descendant's pipe"
        );
        let output = exec_output(outcome);
        assert!(output.failure.is_none(), "{output:?}");
        let (stdout, _, _, _) = split_output(&output);
        assert_eq!(stdout, "started\n");
        assert!(marker.exists(), "the descendant never ran");
        assert_no_survivor(&marker, "a descendant outlived the background command").await;
    }

    /// Cancelling a background command reclaims it and its helper, and the
    /// output read before the cancel is in the result and readable meanwhile.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_background_command_takes_its_helper_and_keeps_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("helper-alive");
        let marker_path = marker.to_string_lossy().to_string();
        let cancel = ExecCancel::new();
        let output = Arc::new(ExecOutputBuffer::new(SecretValues::default()));
        let reader = Arc::clone(&output);
        let stopper = cancel.clone();
        let snapshot = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let tail = reader.tail(4096);
                if tail.stdout.contains("listening") || Instant::now() > deadline {
                    stopper.cancel();
                    return tail;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let outcome = execute_plan_with_output(
            &background_plan(&format!(
                "(while true; do touch '{marker_path}'; sleep 0.05; done) & echo listening; sleep 30"
            )),
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(cancel.subscribe()),
            Some(output),
        )
        .await;
        let running = snapshot.await.unwrap();
        assert_eq!(running.stdout, "listening\n");
        assert_eq!(running.stdout_total_bytes, 10);
        let result = exec_output(outcome);
        assert!(
            result
                .failure
                .as_ref()
                .is_some_and(|e| e.kind == AgentErrorKind::Cancelled),
            "{result:?}"
        );
        let (stdout, _, _, _) = split_output(&result);
        assert_eq!(stdout, "listening\n");
        assert_no_survivor(&marker, "a background helper outlived the cancel").await;
    }

    /// A worker that stops (its run loop shut down or aborted, which drops the
    /// registry's stop guard) cancels its background commands, reclaims their
    /// process groups and sees them deregister before it goes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopping_worker_reclaims_its_background_commands() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("server-alive");
        let marker_path = marker.to_string_lossy().to_string();
        let registry = crate::worker::exec_registry::ExecRegistry::new();
        let guard = registry.stop_on_drop();
        let p = background_plan(&format!(
            "(while true; do touch '{marker_path}'; sleep 0.05; done) & sleep 30"
        ));
        let (cancel, registration) = registry.register(&p.execution_generation);
        let task = tokio::spawn(async move {
            let _registration = registration;
            execute_plan_cancellable(
                &p,
                &SecretValues::default(),
                ExecLaunch::Unrestricted,
                |_| {},
                Some(cancel.subscribe()),
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(marker.exists(), "the background command never ran");

        drop(guard);
        assert!(registry.wait_idle(Duration::from_secs(5)).await);
        let outcome = task.await.unwrap();
        assert!(
            matches!(&outcome, AgentOutcome::Ok(OperationOutput::Exec(o)) if o.failure.as_ref().is_some_and(|e| e.kind == AgentErrorKind::Cancelled)),
            "{outcome:?}"
        );
        assert_no_survivor(&marker, "a background command outlived its worker").await;
    }

    /// The command exits while a process that left its group still holds
    /// stdout, so the drain ends at its deadline before EOF: the bytes held
    /// back as a possible start of an owner secret value are not released
    /// into the result.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_undrained_stream_keeps_a_held_secret_prefix_out_of_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("detached");
        let ready_path = ready.to_string_lossy().to_string();
        let value = "owner-secret-value-0123456789";
        let secrets = SecretValues(
            [("abcdefghijklmnop".to_owned(), value.to_owned())]
                .into_iter()
                .collect(),
        );
        let outcome = execute_plan_cancellable(
            &background_plan(&format!(
                "printf 'ready\\n{}'; \
                 perl -e 'use POSIX; POSIX::setsid(); open my $f, \">\", $ARGV[0]; close $f; sleep 2' '{ready_path}' & \
                 i=0; while [ ! -f '{ready_path}' ] && [ $i -lt 200 ]; do sleep 0.02; i=$((i+1)); done",
                &value[..12]
            )),
            &secrets,
            ExecLaunch::Unrestricted,
            |_| {},
            None,
        )
        .await;
        let output = exec_output(outcome);
        assert!(
            output
                .failure
                .as_ref()
                .is_some_and(|e| e.message.contains("did not reach EOF")),
            "{output:?}"
        );
        let (stdout, _, _, _) = split_output(&output);
        assert_eq!(stdout, "ready\n");
    }

    /// One stream reaches EOF while a process that left the group still holds
    /// the other past the drain deadline: the stream that ended keeps its
    /// whole output, including a last run that only looked like the start of
    /// an owner secret value, and only the held stream counts as cut short.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stream_that_ended_keeps_its_tail_when_the_other_is_not_drained() {
        let value = "owner-secret-value-0123456789";
        let secrets = SecretValues(
            [("abcdefghijklmnop".to_owned(), value.to_owned())]
                .into_iter()
                .collect(),
        );
        for (ended, held, write_to, hold) in [
            ("stdout", "stderr", "", ">/dev/null"),
            ("stderr", "stdout", ">&2", "2>/dev/null"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("detached");
            let ready_path = ready.to_string_lossy().to_string();
            let outcome = execute_plan_cancellable(
                &background_plan(&format!(
                    "printf 'ready\\n{}' {write_to}; \
                     perl -e 'use POSIX; POSIX::setsid(); open my $f, \">\", $ARGV[0]; close $f; sleep 2' '{ready_path}' {hold} & \
                     i=0; while [ ! -f '{ready_path}' ] && [ $i -lt 200 ]; do sleep 0.02; i=$((i+1)); done",
                    &value[..12]
                )),
                &secrets,
                ExecLaunch::Unrestricted,
                |_| {},
                None,
            )
            .await;
            let output = exec_output(outcome);
            let failure = output.failure.as_ref().map(|e| e.message.clone());
            assert_eq!(
                failure,
                Some(format!(
                    "Command output is incomplete: {held} did not reach EOF"
                )),
                "{output:?}"
            );
            let (stdout, stderr, _, _) = split_output(&output);
            let ended_text = if ended == "stdout" { stdout } else { stderr };
            assert_eq!(ended_text, format!("ready\n{}", &value[..12]), "{ended}");
        }
    }

    /// The background result is the redacted tail with the raw totals.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_result_is_the_redacted_tail() {
        let mut p = background_plan(
            "i=0; while [ $i -lt 300 ]; do echo \"line $i password=hunter$i\"; i=$((i+1)); done",
        );
        p.max_stdout_bytes = 512;
        let output = exec_output(execute_plan(&p).await);
        let ExecOutputStreams::Split {
            stdout,
            stdout_truncated,
            stdout_total_bytes,
            ..
        } = &output.streams
        else {
            panic!("non-interactive executor returned PTY output")
        };
        assert!(stdout.len() <= 512 && *stdout_truncated);
        assert!(
            stdout.ends_with("line 299 password=<redacted:password>\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("hunter"));
        assert!(*stdout_total_bytes > 512);
        assert!(!output.redactions.is_empty());
        assert!(output.redactions.iter().all(|kind| kind == "password"));
    }

    /// Reclaiming sends SIGKILL to the whole group without waiting for it to
    /// take effect, so a `touch` already inside its system call may still create
    /// the marker once. A survivor re-creates it every 50 ms, so after one
    /// settling pass any marker that reappears proves a process is still alive.
    #[cfg(unix)]
    async fn assert_no_survivor(marker: &std::path::Path, message: &str) {
        let _ = std::fs::remove_file(marker);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = std::fs::remove_file(marker);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!marker.exists(), "{message}");
    }

    /// Build a plan that runs a shell snippet through the OS default shell.
    /// These tests exercise the executor mechanics directly (not the classifier),
    /// so using the shell here is fine.
    fn plan(snippet: &str, timeout_ms: u32, max_out: u32) -> ExecPlan {
        #[cfg(windows)]
        let (program, argv) = (
            "cmd".to_string(),
            vec!["/C".to_string(), snippet.to_string()],
        );
        #[cfg(not(windows))]
        let (program, argv) = (
            "sh".to_string(),
            vec!["-c".to_string(), snippet.to_string()],
        );
        ExecPlan {
            desktop: None,
            exec_request_id: desk_agent_protocol::exec::ExecRequestId("exec_t".into()),
            // Windows containment uses this value as the job-object name. Keep
            // concurrently running test commands isolated from one another.
            execution_generation: format!("gen_t_{}", uuid::Uuid::new_v4()),
            program,
            argv,
            cwd: None,
            io_mode: desk_agent_protocol::exec::ExecIoMode::NonInteractive,
            shell: ExecShellKind::Native,
            risk: RiskLevel::Low,
            execution_basis: desk_agent_protocol::exec::ExecExecutionBasis::Template,
            template_id: "test".into(),
            approval_id: desk_agent_protocol::exec::ApprovalId("appr_t".into()),
            authorization: Default::default(),
            fingerprint: "fp".into(),
            timeout_ms,
            max_stdout_bytes: max_out,
            max_stderr_bytes: max_out,
            containment: Default::default(),
            snapshot_roots: Vec::new(),
            sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
            run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
        }
    }

    fn exec_output(outcome: AgentOutcome) -> ExecOutput {
        match outcome {
            AgentOutcome::Ok(OperationOutput::Exec(o)) => o,
            other => panic!("expected exec output, got {other:?}"),
        }
    }

    fn split_output(output: &ExecOutput) -> (&str, &str, bool, bool) {
        match &output.streams {
            ExecOutputStreams::Split {
                stdout,
                stderr,
                stdout_truncated,
                stderr_truncated,
                ..
            } => (stdout, stderr, *stdout_truncated, *stderr_truncated),
            ExecOutputStreams::PtyCombined { .. } => {
                panic!("non-interactive executor returned PTY output")
            }
        }
    }

    #[tokio::test]
    async fn runs_and_captures_stdout() {
        let out = exec_output(execute_plan(&plan("echo hello", 10_000, 65_536)).await);
        assert_eq!(out.exit_code, Some(0));
        let (stdout, _, stdout_truncated, _) = split_output(&out);
        assert!(stdout.contains("hello"), "stdout was {stdout:?}");
        assert!(!stdout_truncated);
    }

    #[tokio::test]
    async fn cancellation_preserves_output_and_prestart_cancel_does_not_spawn() {
        let cancelled = ExecCancel::new();
        cancelled.cancel();
        let output = exec_output(
            execute_plan_cancellable(
                &plan("echo must-not-run", 5000, 4096),
                &SecretValues::default(),
                ExecLaunch::Unrestricted,
                |report| assert!(matches!(report, ExecSpawnReport::Failed { .. })),
                Some(cancelled.subscribe()),
            )
            .await,
        );
        assert!(!output.started);
        assert_eq!(output.exit_code, None);
        #[cfg(windows)]
        let script = "echo retained-before-cancel & ping -n 20 127.0.0.1 >nul";
        #[cfg(unix)]
        let script = "echo retained-before-cancel; sleep 20";
        let stop = ExecCancel::new();
        let token = stop.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            token.cancel();
        });
        let output = exec_output(
            execute_plan_cancellable(
                &plan(script, 5000, 4096),
                &SecretValues::default(),
                ExecLaunch::Unrestricted,
                |_| {},
                Some(stop.subscribe()),
            )
            .await,
        );
        cancel_task.await.unwrap();
        assert!(output.started);
        assert_eq!(
            output.failure.as_ref().unwrap().kind,
            AgentErrorKind::Cancelled
        );
        assert!(
            split_output(&output).0.contains("retained-before-cancel"),
            "{output:?}"
        );
    }

    #[tokio::test]
    async fn read_failure_keeps_prior_bytes_and_native_error() {
        struct Broken(bool);
        impl AsyncRead for Broken {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.0 {
                    return std::task::Poll::Ready(Err(std::io::Error::from_raw_os_error(5)));
                }
                self.0 = true;
                buffer.put_slice(b"retained");
                std::task::Poll::Ready(Ok(()))
            }
        }
        let mut capture = Capture::default();
        read_into(&mut Some(Broken(false)), 4096, &mut capture, None).await;
        assert_eq!(capture.bytes, b"retained");
        assert_eq!(capture.error.unwrap().raw_os_error(), Some(5));
        assert!(!capture.eof);
    }

    #[tokio::test]
    async fn timeout_preserves_both_output_streams() {
        #[cfg(windows)]
        let script = "echo retained-out & echo retained-err 1>&2 & ping -n 20 127.0.0.1 >nul";
        #[cfg(unix)]
        let script = "echo retained-out; echo retained-err >&2; sleep 20";
        let out = exec_output(execute_plan(&plan(script, 800, 4096)).await);
        assert!(out.started);
        assert_eq!(out.failure.as_ref().unwrap().kind, AgentErrorKind::Timeout);
        let (stdout, stderr, _, _) = split_output(&out);
        assert!(stdout.contains("retained-out"), "{out:?}");
        assert!(stderr.contains("retained-err"), "{out:?}");
    }

    #[tokio::test]
    async fn reports_nonzero_exit_code() {
        let out = exec_output(execute_plan(&plan("exit 3", 10_000, 65_536)).await);
        assert_eq!(out.exit_code, Some(3));
    }

    #[tokio::test]
    async fn truncates_oversized_stdout() {
        // Emit far more than the 8-byte cap.
        let out = exec_output(execute_plan(&plan("echo abcdefghijklmnop", 10_000, 8)).await);
        let (stdout, _, stdout_truncated, _) = split_output(&out);
        assert!(stdout_truncated);
        assert!(stdout.len() <= 8);
    }

    #[tokio::test]
    async fn reports_the_raw_bytes_each_stream_wrote_beyond_the_cap() {
        // 17 bytes on stdout ("abcdefghijklmnop" + newline), 4 on stderr.
        #[cfg(windows)]
        let snippet = "echo abcdefghijklmnop& echo err 1>&2";
        #[cfg(not(windows))]
        let snippet = "echo abcdefghijklmnop; echo err >&2";
        let out = exec_output(execute_plan(&plan(snippet, 10_000, 8)).await);
        let ExecOutputStreams::Split {
            stdout,
            stdout_total_bytes,
            stderr_total_bytes,
            stdout_truncated,
            ..
        } = &out.streams
        else {
            panic!("non-interactive executor returned PTY output")
        };
        assert!(*stdout_truncated && stdout.len() <= 8);
        #[cfg(not(windows))]
        assert_eq!((*stdout_total_bytes, *stderr_total_bytes), (17, 4));
        #[cfg(windows)]
        assert!(*stdout_total_bytes >= 17 && *stderr_total_bytes >= 4);
    }

    #[tokio::test]
    async fn redacts_secrets_in_output() {
        // An AWS access key id in stdout must be scrubbed before it leaves the
        // worker, and counted in `redactions`.
        let out =
            exec_output(execute_plan(&plan("echo AKIAIOSFODNN7EXAMPLE", 10_000, 65_536)).await);
        let (stdout, _, _, _) = split_output(&out);
        assert!(
            !stdout.contains("AKIAIOSFODNN7EXAMPLE"),
            "raw secret leaked: {stdout:?}"
        );
        assert!(
            stdout.contains("<redacted"),
            "no redaction marker: {stdout:?}"
        );
        assert!(!out.redactions.is_empty(), "redaction not counted");
    }

    #[tokio::test]
    async fn redacts_secret_straddling_the_cap_boundary() {
        // The AWS key begins before the payload cap but extends past it. Cutting
        // to the cap before redaction would leave its (pattern-unmatchable)
        // prefix in the output; the redaction margin lets the redactor see the
        // whole token and scrub it before the final cut.
        let secret = "AKIAIOSFODNN7EXAMPLE"; // 20 chars, fixed-length pattern
        let snippet = format!("echo head {secret}");
        // "head " = 5 chars; cap = 12 falls in the middle of the key.
        let out = exec_output(execute_plan(&plan(&snippet, 10_000, 12)).await);
        let (stdout, _, stdout_truncated, _) = split_output(&out);
        assert!(
            !stdout.contains("AKIA"),
            "partial secret leaked across the cap: {stdout:?}"
        );
        assert!(
            out.redactions.iter().any(|k| k == "aws_access_key"),
            "straddling secret was not matched: {:?}",
            out.redactions
        );
        assert!(stdout_truncated);
    }

    #[tokio::test]
    async fn caps_retained_output_to_limit() {
        // Far more than the cap is emitted; only `max_stdout_bytes` are retained
        // (the rest is drained), bounding worker memory regardless of volume.
        let big = "x".repeat(5000);
        let out = exec_output(execute_plan(&plan(&format!("echo {big}"), 10_000, 256)).await);
        let (stdout, _, stdout_truncated, _) = split_output(&out);
        assert!(stdout_truncated);
        assert!(stdout.len() <= 256, "retained {} bytes", stdout.len());
    }

    #[tokio::test]
    async fn times_out_and_kills_long_command() {
        #[cfg(windows)]
        let snippet = "for /L %i in (1,1,2147483647) do @rem";
        #[cfg(not(windows))]
        let snippet = "sleep 5";
        let outcome = execute_plan(&plan(snippet, 300, 65_536)).await;
        let output = exec_output(outcome);
        assert_eq!(output.failure.unwrap().kind, AgentErrorKind::Timeout);
    }

    #[tokio::test]
    async fn missing_program_is_an_error() {
        let mut p = plan("echo hi", 10_000, 65_536);
        p.program = "lcxbox-definitely-not-a-real-binary".into();
        p.argv = Vec::new();
        let output = exec_output(execute_plan(&p).await);
        assert!(!output.started);
        assert_eq!(output.failure.unwrap().kind, AgentErrorKind::Internal);
        assert_eq!(
            output.diagnostics[0].stage,
            DiagnosticStage::ProcessCreation
        );
        assert!(!output.diagnostics[0].message.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_execution_exposes_redacted_live_output_tail_while_running() {
        let cancel = ExecCancel::new();
        let output = Arc::new(ExecOutputBuffer::new(SecretValues::default()));
        let reader = Arc::clone(&output);
        let stopper = cancel.clone();
        let poller = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let tail = reader.tail(4096);
                if tail.stdout.contains("live-fg-line") && !tail.stderr.is_empty()
                    || Instant::now() > deadline
                {
                    stopper.cancel();
                    return tail;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let outcome = execute_plan_with_output(
            &plan(
                "echo live-fg-line AKIAIOSFODNN7EXAMPLE; echo live-fg-err >&2; sleep 10",
                10_000,
                4096,
            ),
            &SecretValues::default(),
            ExecLaunch::Unrestricted,
            |_| {},
            Some(cancel.subscribe()),
            Some(output),
        )
        .await;
        let running = poller.await.unwrap();
        assert!(
            running.stdout.contains("live-fg-line"),
            "running foreground tail missed stdout: {running:?}"
        );
        assert!(
            !running.stdout.contains("AKIAIOSFODNN7EXAMPLE"),
            "running foreground tail leaked secret: {running:?}"
        );
        assert!(
            running.stdout.contains("<redacted"),
            "running foreground tail did not redact secret: {running:?}"
        );
        assert!(
            running.stderr.contains("live-fg-err"),
            "running foreground tail missed stderr: {running:?}"
        );
        let final_out = exec_output(outcome);
        assert_eq!(
            final_out.failure.as_ref().map(|e| e.kind),
            Some(AgentErrorKind::Cancelled)
        );
        let (final_stdout, final_stderr, _, _) = split_output(&final_out);
        assert!(final_stdout.contains("live-fg-line"), "{final_out:?}");
        assert!(
            !final_stdout.contains("AKIAIOSFODNN7EXAMPLE"),
            "{final_out:?}"
        );
        assert!(final_stderr.contains("live-fg-err"), "{final_out:?}");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn failing_sandboxed_command_with_empty_roots_emits_diagnostic_hint() {
        let support = crate::worker::exec_sandbox::sandbox_support();
        if support != desk_agent_protocol::exec::ExecSandboxSupport::Supported {
            return;
        }
        let private = tempfile::tempdir().unwrap();
        let private_path = std::fs::canonicalize(private.path()).unwrap();
        let sandbox = crate::worker::exec_sandbox::ExecSandbox::start(
            Some(private_path.clone()),
            crate::worker::exec_snapshot::ProtectedRoots::new(None, Vec::new(), [private_path]),
            Vec::new(),
        );
        let prepared = sandbox.prepare_handles(&[], None).unwrap();
        let mut p = plan("exit 1", 5_000, 4096);
        p.sandbox_mode = desk_agent_protocol::exec::ExecSandboxMode::Sandboxed;
        let out = exec_output(
            execute_plan_with_output(
                &p,
                &SecretValues::default(),
                crate::worker::exec_sandbox::ExecLaunch::Sandboxed(prepared),
                |_| {},
                None,
                None,
            )
            .await,
        );
        assert_eq!(out.exit_code, Some(1));
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.domain == "exec_sandbox"
                    && d.message.contains("no writable directory roots")),
            "expected empty_write_roots_hint diagnostic, got: {:?}",
            out.diagnostics
        );
    }
}
