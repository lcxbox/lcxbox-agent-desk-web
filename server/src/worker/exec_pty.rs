//! Worker-side one-shot PTY execution for an approved [`ExecPlan`].
//!
//! This is intentionally separate from both non-interactive exec and the
//! long-lived user terminal feature. It accepts exact argv only, retains no
//! input bytes, and owns one bounded live-output relay for the lifetime of one
//! approved execution.

use std::sync::Arc;
// Only the Unix PTY runner polls descriptors directly.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "exec_pty_io_unix.rs"]
pub(crate) mod native_io;

use desk_agent_protocol::exec::ExecPlan;
use desk_agent_protocol::{AgentError, AgentErrorKind, AgentOutcome};
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use desk_agent_protocol::{ExecOutput, ExecOutputStreams, OperationOutput};
use desk_ipc_protocol::dual_transport::EventSender;
use desk_ipc_protocol::message::{ExecSpawnReport, WorkerToService};
use tokio::sync::watch;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
use crate::agent_adapter::redaction::{Redactor, RegexRedactor};
use crate::model::settings::AiExecutionPolicy;
use crate::worker::exec_registry::ExecRegistry;
use crate::worker::exec_sandbox::ExecLaunch;

/// A small queue is deliberate: terminal bytes are ordered and may not be
/// dropped. If the event transport cannot keep up, the reader cancels the
/// command instead of buffering an unbounded transcript in the worker.
const LIVE_OUTPUT_QUEUE_CAP: usize = 8;
const LIVE_OUTPUT_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecPtyCapabilities {
    pub exec_pty: bool,
    pub exec_pty_elevation: bool,
}

/// Capabilities available in this process right now. Interactive elevation is
/// true only after the root ServiceDaemon completed its systemd/cgroup/trusted-
/// launcher readiness probe; a root portable process does not gain it.
pub fn runtime_support() -> ExecPtyCapabilities {
    ExecPtyCapabilities {
        exec_pty: cfg!(any(target_os = "linux", target_os = "macos")),
        exec_pty_elevation: cfg!(target_os = "linux") && elevation_runtime_ready(),
    }
}

fn elevation_runtime_ready() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::daemon::linux_exec_pty::runtime_ready()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Effective capabilities after intersecting runtime support with the
/// machine-wide local policy. Elevation can never be advertised without the
/// ordinary PTY transport it depends on.
pub fn effective_capabilities(policy: &AiExecutionPolicy) -> ExecPtyCapabilities {
    effective_capabilities_for(policy, runtime_support())
}

fn effective_capabilities_for(
    policy: &AiExecutionPolicy,
    support: ExecPtyCapabilities,
) -> ExecPtyCapabilities {
    let exec_pty = support.exec_pty && policy.exec_pty_enabled;
    ExecPtyCapabilities {
        exec_pty,
        exec_pty_elevation: exec_pty
            && support.exec_pty_elevation
            && policy.interactive_elevation_enabled,
    }
}

/// Shared PTY result projector for worker-owned ordinary PTYs and daemon-owned
/// root-contained PTYs. Raw terminal control strings and unredacted bytes never
/// cross into the model-visible result.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn finish_combined_result(
    exit_code: i32,
    duration: std::time::Duration,
    retained: &[u8],
    overflowed: bool,
    cap: usize,
) -> AgentOutcome {
    let projected = project_terminal_text(retained);
    let redacted = match RegexRedactor::new().redact(&projected) {
        Ok(redacted) => redacted,
        Err(_) => {
            return AgentOutcome::Err(agent_error(
                AgentErrorKind::RedactionFailed,
                "PTY output withheld: redaction failed".to_string(),
            ));
        }
    };
    let (terminal, truncated) = finalize_combined(redacted.text, cap, overflowed);
    AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
        started: true,
        termination_signal: None,
        failure: (exit_code != 0).then(|| {
            agent_error(
                AgentErrorKind::Internal,
                format!("PTY command exited with status {exit_code}"),
            )
        }),
        diagnostics: vec![],
        exit_code: Some(exit_code),
        streams: ExecOutputStreams::PtyCombined {
            terminal,
            truncated,
        },
        duration_ms: duration.as_millis().min(u32::MAX as u128) as u32,
        redactions: redacted.kinds,
        file_changes: None,
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn finalize_combined(text: String, cap: usize, overflowed: bool) -> (String, bool) {
    if text.len() <= cap && !overflowed {
        return (text, false);
    }
    let mut end = cap.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// Stopped PTYs retain the same combined, redacted stream as normal exits.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn finish_stopped_result(
    exit_code: Option<i32>,
    signal: Option<&str>,
    reason: desk_agent_protocol::exec_pty::PtyCloseReason,
    duration: std::time::Duration,
    retained: &[u8],
    overflowed: bool,
    cap: usize,
) -> AgentOutcome {
    use desk_agent_protocol::exec_pty::PtyCloseReason;
    let mut outcome =
        finish_combined_result(exit_code.unwrap_or(0), duration, retained, overflowed, cap);
    if let AgentOutcome::Ok(OperationOutput::Exec(output)) = &mut outcome {
        output.exit_code = exit_code;
        let kind = match reason {
            PtyCloseReason::Exited => None,
            PtyCloseReason::TimedOut => Some(AgentErrorKind::Timeout),
            PtyCloseReason::Cancelled
            | PtyCloseReason::CarrierDisconnected
            | PtyCloseReason::SlowConsumer
            | PtyCloseReason::SessionStale
            | PtyCloseReason::SequenceViolation => Some(AgentErrorKind::Cancelled),
            PtyCloseReason::OutcomeUnknown | PtyCloseReason::InternalError => {
                Some(AgentErrorKind::Internal)
            }
        };
        if let Some(kind) = kind {
            output.failure = Some(agent_error(
                kind,
                format!(
                    "PTY command started and stopped: {reason:?}; retained terminal output follows"
                ),
            ));
        }
        if exit_code.is_none() && output.failure.is_none() {
            output.failure = Some(agent_error(
                AgentErrorKind::Internal,
                match signal {
                    Some(signal) => format!(
                        "PTY command terminated by signal ({signal}); inspect retained terminal output"
                    ),
                    None => "PTY exit status unavailable".into(),
                },
            ));
        }
    }
    outcome
}

/// Plain text of a terminal stream. Escape sequences are parsed on decoded
/// characters, so a UTF-8 continuation byte is never taken for an 8-bit C1
/// control; C1 controls count only as their code points U+0080..=U+009F.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn project_terminal_text(bytes: &[u8]) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Ground,
        Escape,
        Csi,
        String,
        StringEscape,
    }

    let mut state = State::Ground;
    let decoded = String::from_utf8_lossy(bytes);
    let mut plain = String::with_capacity(decoded.len());
    for ch in decoded.chars() {
        state = match state {
            State::Ground => match ch {
                '\u{1b}' => State::Escape,
                '\u{9b}' => State::Csi,
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => State::String,
                '\n' | '\r' | '\t' => {
                    plain.push(ch);
                    State::Ground
                }
                '\u{8}' => {
                    plain.pop();
                    State::Ground
                }
                '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => State::Ground,
                _ => {
                    plain.push(ch);
                    State::Ground
                }
            },
            State::Escape => match ch {
                '[' => State::Csi,
                ']' | 'P' | 'X' | '^' | '_' => State::String,
                '\u{20}'..='\u{2f}' => State::Escape,
                _ => State::Ground,
            },
            State::Csi => {
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    State::Ground
                } else {
                    State::Csi
                }
            }
            State::String => match ch {
                '\u{7}' => State::Ground,
                '\u{1b}' => State::StringEscape,
                _ => State::String,
            },
            State::StringEscape => match ch {
                '\\' => State::Ground,
                '\u{1b}' => State::StringEscape,
                _ => State::String,
            },
        };
    }
    plain
}

#[allow(
    clippy::too_many_arguments,
    reason = "explicit per-call inputs shared by platform backends; grouping them is a separate refactor"
)]
pub(crate) async fn execute_pty_plan_cancellable(
    plan: &ExecPlan,
    launch: ExecLaunch,
    exec_pty_enabled: bool,
    exec_pty_elevation_enabled: bool,
    stream_id: String,
    session_target_id: String,
    registration_generation: u64,
    worker_incarnation: u64,
    registry: ExecRegistry,
    cancel: watch::Receiver<bool>,
    event_sender: Arc<dyn EventSender<WorkerToService>>,
    on_spawn: impl FnOnce(ExecSpawnReport) + Send + 'static,
) -> AgentOutcome {
    if !exec_pty_enabled {
        on_spawn(ExecSpawnReport::Failed {
            reason: "interactive execution is not enabled on this host".to_string(),
        });
        return AgentOutcome::Err(agent_error(
            AgentErrorKind::UnsupportedCapability,
            "interactive execution is not enabled on this host".to_string(),
        ));
    }
    if plan.requires_root_pty_containment() && !exec_pty_elevation_enabled {
        on_spawn(ExecSpawnReport::Failed {
            reason: "interactive elevation is not enabled on this host".to_string(),
        });
        return AgentOutcome::Err(agent_error(
            AgentErrorKind::UnsupportedCapability,
            "interactive elevation is not enabled on this host".to_string(),
        ));
    }
    let (live_tx, mut live_rx) = tokio::sync::mpsc::channel(LIVE_OUTPUT_QUEUE_CAP);
    let relay_registry = registry.clone();
    let relay_generation = plan.execution_generation.clone();
    let relay = tokio::spawn(async move {
        while let Some(message) = live_rx.recv().await {
            match tokio::time::timeout(LIVE_OUTPUT_SEND_TIMEOUT, event_sender.send(message)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::warn!(
                        "PTY event transport closed; cancelling generation={} error={error}",
                        relay_generation
                    );
                    relay_registry.cancel(&relay_generation);
                    break;
                }
                Err(_) => {
                    log::warn!(
                        "PTY event transport was a slow consumer; cancelling generation={}",
                        relay_generation
                    );
                    relay_registry.cancel(&relay_generation);
                    break;
                }
            }
        }
    });

    let owned_plan = plan.clone();
    let blocking_registry = registry.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        platform::run(
            owned_plan,
            launch,
            stream_id,
            session_target_id,
            registration_generation,
            worker_incarnation,
            blocking_registry,
            cancel,
            live_tx,
            on_spawn,
        )
    })
    .await;

    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => AgentOutcome::Err(agent_error(
            AgentErrorKind::Internal,
            format!("PTY executor task failed: {error}"),
        )),
    };
    // `run` owns and drops the final sender. Draining here preserves frame order:
    // Opened -> Output* -> Closed before the execution result is emitted by the
    // caller on the ordinary lifecycle lane.
    let _ = relay.await;
    outcome
}

pub(crate) fn agent_error(kind: AgentErrorKind, message: String) -> AgentError {
    AgentError {
        kind,
        message,
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod gate_tests {
    #[test]
    fn projector_keeps_characters_whose_utf8_bytes_look_like_c1_controls() {
        // "是" is e6 98 af, "吐" e5 90 90 and "🙂" f0 9f 99 82.
        let input = "是\x1b[36m吐\x1b[0m 🙂 after\r\nnext\n".as_bytes();
        assert_eq!(
            super::project_terminal_text(input),
            "是吐 🙂 after\r\nnext\n"
        );
    }

    #[test]
    fn projector_removes_c1_controls_and_backspaces_whole_characters() {
        let input = "a\u{9b}31mb\u{9d}0;title\u{7}c\u{85}d中\x08e".as_bytes();
        assert_eq!(super::project_terminal_text(input), "abcde");
    }

    #[test]
    fn a_signal_terminated_pty_names_its_signal_instead_of_an_unknown_status() {
        use desk_agent_protocol::{AgentOutcome, OperationOutput, exec_pty::PtyCloseReason};
        let failure = |signal| {
            let outcome = super::finish_stopped_result(
                None,
                signal,
                PtyCloseReason::Exited,
                std::time::Duration::from_millis(5),
                b"before_term\r\n",
                false,
                4096,
            );
            let AgentOutcome::Ok(OperationOutput::Exec(output)) = outcome else {
                panic!("missing receipt")
            };
            assert!(output.exit_code.is_none() && !output.succeeded());
            output.failure.unwrap().message
        };
        let signalled = failure(Some("Terminated: 15"));
        assert!(signalled.contains("terminated by signal (Terminated: 15)"));
        assert!(!signalled.contains("unavailable"));
        assert_eq!(failure(None), "PTY exit status unavailable");
    }

    #[test]
    fn stopped_pty_keeps_output_and_nullable_exit_without_fabricating_success() {
        use desk_agent_protocol::{
            AgentErrorKind, AgentOutcome, ExecOutputStreams, OperationOutput,
        };
        let outcome = super::finish_stopped_result(
            None,
            None,
            desk_agent_protocol::exec_pty::PtyCloseReason::TimedOut,
            std::time::Duration::from_secs(1),
            b"retained terminal",
            false,
            4096,
        );
        let AgentOutcome::Ok(OperationOutput::Exec(output)) = outcome else {
            panic!("missing receipt")
        };
        assert!(output.started && output.exit_code.is_none() && !output.succeeded());
        assert_eq!(output.failure.unwrap().kind, AgentErrorKind::Timeout);
        assert!(
            matches!(output.streams, ExecOutputStreams::PtyCombined { terminal, .. } if terminal == "retained terminal")
        );
    }
    use super::{
        ExecPtyCapabilities, effective_capabilities, effective_capabilities_for, runtime_support,
    };
    use crate::model::settings::AiExecutionPolicy;

    #[test]
    fn local_policy_only_narrows_runtime_support() {
        let support = runtime_support();
        let mut policy = AiExecutionPolicy::default();

        assert_eq!(effective_capabilities(&policy).exec_pty, support.exec_pty);
        assert!(!effective_capabilities(&policy).exec_pty_elevation);

        policy.exec_pty_enabled = false;
        policy.interactive_elevation_enabled = true;
        assert!(!effective_capabilities(&policy).exec_pty);
        assert!(!effective_capabilities(&policy).exec_pty_elevation);
    }

    #[test]
    fn elevation_requires_both_runtime_and_both_host_switches() {
        let ready = ExecPtyCapabilities {
            exec_pty: true,
            exec_pty_elevation: true,
        };
        let mut policy = AiExecutionPolicy::default();
        assert!(!effective_capabilities_for(&policy, ready).exec_pty_elevation);

        policy.interactive_elevation_enabled = true;
        assert!(effective_capabilities_for(&policy, ready).exec_pty_elevation);

        policy.exec_pty_enabled = false;
        assert!(!effective_capabilities_for(&policy, ready).exec_pty_elevation);

        policy.exec_pty_enabled = true;
        assert!(
            !effective_capabilities_for(
                &policy,
                ExecPtyCapabilities {
                    exec_pty: true,
                    exec_pty_elevation: false,
                },
            )
            .exec_pty_elevation
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod platform {
    use desk_agent_protocol::OperationOutput;
    use desk_agent_protocol::native_diagnostic::{DiagnosticStage, NativeDiagnostic};
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    use desk_agent_protocol::exec::{ExecIoMode, ExecPlan};
    use desk_agent_protocol::exec_pty::{
        PtyCloseReason, PtyOutputFrame, PtyStreamClosed, PtyStreamOpened,
    };
    use desk_agent_protocol::{AgentErrorKind, AgentOutcome, exec_pty::MAX_PTY_DATA_FRAME_BYTES};
    use desk_ipc_protocol::message::{ExecSpawnReport, WorkerToService};
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use tokio::sync::{mpsc, watch};

    #[cfg(test)]
    use crate::worker::exec_pty::project_terminal_text;
    use crate::worker::exec_pty::{agent_error, finish_stopped_result, native_io};
    use crate::worker::exec_registry::ExecRegistry;
    use crate::worker::exec_sandbox::ExecLaunch;
    use desk_agent_protocol::ExecOutputStreams;

    const ELEVATION_REFUSED: &str =
        "interactive elevation cannot run in a session worker; it needs the root PTY executor";
    const REDACTION_MARGIN: usize = 8 * 1024;
    const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(15);
    const STREAM_OK: u8 = 0;
    const STREAM_SLOW: u8 = 1;
    const STREAM_CLOSED: u8 = 2;

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        plan: ExecPlan,
        launch: ExecLaunch,
        stream_id: String,
        session_target_id: String,
        registration_generation: u64,
        worker_incarnation: u64,
        registry: ExecRegistry,
        cancel: watch::Receiver<bool>,
        live_tx: mpsc::Sender<WorkerToService>,
        on_spawn: impl FnOnce(ExecSpawnReport),
    ) -> AgentOutcome {
        let (launch, directory) = launch.split_directory();
        let sandbox = match launch {
            ExecLaunch::Unrestricted => None,
            ExecLaunch::SandboxedTerminal { sandbox, roots } => Some((sandbox, roots)),
            ExecLaunch::InDirectory(..) | ExecLaunch::Sandboxed(_) | ExecLaunch::Refused(_) => {
                let reason = match launch {
                    ExecLaunch::Refused(error) => {
                        format!("the command sandbox is unavailable: {error}")
                    }
                    _ => "a pipe launch requires the pipe executor".to_owned(),
                };
                on_spawn(ExecSpawnReport::Failed {
                    reason: reason.clone(),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::UnsupportedCapability,
                    format!("Command was not started: {reason}"),
                ));
            }
        };
        let (rows, cols) = match plan.io_mode {
            ExecIoMode::Pty {
                initial_rows,
                initial_cols,
            } => (initial_rows, initial_cols),
            ExecIoMode::NonInteractive => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: "non-interactive plans require the pipe executor".to_string(),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::InvalidInput,
                    "non-interactive plans require the pipe executor".to_string(),
                ));
            }
        };
        if let Err(error) = plan.io_mode.validate() {
            on_spawn(ExecSpawnReport::Failed {
                reason: error.to_string(),
            });
            return AgentOutcome::Err(agent_error(AgentErrorKind::InvalidInput, error.to_string()));
        }
        // Interactive elevation needs a root executor that can reclaim the
        // elevated process. Letting a session worker run the wrapper would
        // provide a prompt without the containment the approval means.
        if plan.requires_root_pty_containment() {
            on_spawn(ExecSpawnReport::Failed {
                reason: ELEVATION_REFUSED.to_string(),
            });
            return AgentOutcome::Err(agent_error(
                AgentErrorKind::InvalidInput,
                ELEVATION_REFUSED.to_string(),
            ));
        }

        let opened = PtyStreamOpened {
            task_id: plan.exec_request_id.0.clone(),
            execution_generation: plan.execution_generation.clone(),
            stream_id: stream_id.clone(),
            session_target_id,
            registration_generation,
            worker_incarnation,
        };
        if let Err(error) = opened.validate() {
            on_spawn(ExecSpawnReport::Failed {
                reason: error.to_string(),
            });
            return AgentOutcome::Err(agent_error(AgentErrorKind::InvalidInput, error.to_string()));
        }

        let pair = match native_pty_system().openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(pair) => pair,
            Err(error) => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: format!("failed to allocate PTY: {error}"),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    format!("failed to allocate PTY: {error}"),
                ));
            }
        };
        let poll_fd = match native_io::duplicate(pair.master.as_raw_fd()) {
            Ok(fd) => fd,
            Err(error) => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: format!("Cannot poll PTY output: {error}"),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    format!("Cannot poll PTY output: {error}"),
                ));
            }
        };
        let mut reader = match pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(error) => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: format!("failed to open PTY output: {error}"),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    format!("failed to open PTY output: {error}"),
                ));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(writer) => writer,
            Err(error) => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: format!("failed to open PTY input: {error}"),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    format!("failed to open PTY input: {error}"),
                ));
            }
        };
        // Kept until the process group was reclaimed: dropping it removes
        // the execution's temporary directory.
        let prepared = match &sandbox {
            None => None,
            Some((sandbox, roots)) => {
                // Without its name the terminal would not be writable by path
                // inside the sandbox; refuse instead of running half-working.
                let prepared = pair
                    .master
                    .tty_name()
                    .ok_or_else(|| "the terminal device has no name".to_owned())
                    .and_then(|tty| {
                        sandbox
                            .prepare(roots, Some(tty.as_path()))
                            .map_err(|error| error.to_string())
                    });
                match prepared {
                    Ok(prepared) => Some(prepared),
                    Err(error) => {
                        let reason = format!("the command sandbox is unavailable: {error}");
                        on_spawn(ExecSpawnReport::Failed {
                            reason: reason.clone(),
                        });
                        return AgentOutcome::Err(agent_error(
                            AgentErrorKind::UnsupportedCapability,
                            format!("Command was not started: {reason}"),
                        ));
                    }
                }
            }
        };
        let mut command = CommandBuilder::new(&plan.program);
        command.args(&plan.argv);
        command.env("TERM", "xterm-256color");
        if let Some(dir) = &directory {
            command.cwd(&dir.path);
        } else if let Some(cwd) = &plan.cwd {
            command.cwd(cwd);
        }
        let started = Instant::now();
        // The slave is consumed on both paths so the executor never keeps the
        // terminal open after the child started.
        let slave = pair.slave;
        let spawned = match &prepared {
            None => {
                let spawned = slave.spawn_command(command);
                drop(slave);
                spawned
            }
            Some(prepared) => {
                for (name, value) in prepared.environment() {
                    command.env(name, value);
                }
                prepared.spawn_pty(slave, command)
            }
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                on_spawn(ExecSpawnReport::Failed {
                    reason: format!("failed to start PTY command: {error}"),
                });
                return AgentOutcome::Err(agent_error(
                    AgentErrorKind::Internal,
                    format!("failed to start PTY command: {error}"),
                ));
            }
        };
        // portable-pty starts the child with `setsid()`, so its PID is the id
        // of the command's initial process group. Taking it from the child
        // instead of the terminal's foreground group keeps it valid after the
        // leader exited.
        let Some(leader) = child.process_id().map(|pid| pid as libc::pid_t) else {
            let _ = child.kill();
            let _ = child.wait();
            on_spawn(ExecSpawnReport::Failed {
                reason: "the PTY command has no process id".to_string(),
            });
            return AgentOutcome::Err(agent_error(
                AgentErrorKind::Internal,
                "the PTY command has no process id".to_string(),
            ));
        };

        on_spawn(ExecSpawnReport::Started {
            containment_identity: Some(format!("pgid:{leader}")),
        });
        if let Err(error) = registry.attach_pty(
            &plan.execution_generation,
            stream_id.clone(),
            opened.session_target_id.clone(),
            registration_generation,
            worker_incarnation,
            writer,
            pair.master,
        ) {
            let _ = reclaim_group(leader);
            let _ = child.kill();
            let _ = child.wait();
            return AgentOutcome::Err(agent_error(AgentErrorKind::Cancelled, error));
        }

        if live_tx
            .try_send(WorkerToService::ExecPtyOpened(opened.clone()))
            .is_err()
        {
            let _ = reclaim_group(leader);
            let _ = child.kill();
            let _ = child.wait();
            registry.detach_pty(&plan.execution_generation);
            return AgentOutcome::Err(agent_error(
                AgentErrorKind::Cancelled,
                "PTY live-output carrier is unavailable".to_string(),
            ));
        }

        let stream_state = std::sync::Arc::new(AtomicU8::new(STREAM_OK));
        let reader_state = std::sync::Arc::clone(&stream_state);
        let reader_tx = live_tx.clone();
        let frame_header = PtyOutputFrame {
            stream_id: stream_id.clone(),
            execution_generation: plan.execution_generation.clone(),
            session_target_id: opened.session_target_id.clone(),
            registration_generation,
            worker_incarnation,
            sequence: 0,
            data: Vec::new(),
        };
        let result_cap =
            (plan.max_stdout_bytes as usize).saturating_add(plan.max_stderr_bytes as usize);
        let drain_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop = Arc::clone(&drain_stop);
        let reader_task = std::thread::spawn(move || {
            read_output(
                &mut reader,
                poll_fd,
                reader_stop,
                reader_tx,
                frame_header,
                result_cap,
                reader_state,
            )
        });

        let timeout = Duration::from_millis(plan.timeout_ms as u64);
        let mut close_reason = PtyCloseReason::Exited;
        let mut diagnostics = Vec::new();
        let mut status = None;
        // The leader is only observed here, never reaped: its PID stays
        // taken until the group signal below was sent, so the group id cannot
        // be reused by an unrelated process group in between.
        let mut leader_exited = false;
        let mut leader_lost = false;
        loop {
            if *cancel.borrow() {
                close_reason = registry
                    .pty_stop_reason(&plan.execution_generation)
                    .unwrap_or(PtyCloseReason::Cancelled);
                break;
            }
            match stream_state.load(Ordering::Acquire) {
                STREAM_SLOW => {
                    close_reason = PtyCloseReason::SlowConsumer;
                    break;
                }
                STREAM_CLOSED => {
                    close_reason = PtyCloseReason::CarrierDisconnected;
                    break;
                }
                _ => {}
            }
            if started.elapsed() >= timeout {
                close_reason = PtyCloseReason::TimedOut;
                break;
            }
            match observe_exit(leader) {
                Ok(true) => {
                    leader_exited = true;
                    break;
                }
                Ok(false) => std::thread::sleep(CHILD_POLL_INTERVAL),
                Err(error) => {
                    log::warn!(
                        "PTY child wait failed generation={} error={error}",
                        plan.execution_generation
                    );
                    diagnostics.push(NativeDiagnostic::new(
                        DiagnosticStage::ProcessWait,
                        "wait PTY process",
                        "io",
                        None,
                        &error.to_string(),
                    ));
                    close_reason = PtyCloseReason::OutcomeUnknown;
                    // Without the leader the group id may already be reused:
                    // no signal is sent by number any more.
                    leader_lost = error.raw_os_error() == Some(libc::ECHILD);
                    break;
                }
            }
        }

        if !leader_lost {
            // Reclaim the process group on every path, including a successful
            // direct child exit, so a background helper cannot outlive the
            // approved command.
            if let Err(error) = reclaim_group(leader) {
                diagnostics.push(error);
                close_reason = PtyCloseReason::OutcomeUnknown;
            }
            if !leader_exited && let Err(error) = child.kill() {
                diagnostics.push(NativeDiagnostic::new(
                    DiagnosticStage::ProcessCleanup,
                    "kill PTY child",
                    "io",
                    None,
                    &error.to_string(),
                ));
            }
            // Only now the leader is reaped and its exit status read.
            let reap_deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < reap_deadline {
                match child.try_wait() {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        break;
                    }
                    Ok(None) => std::thread::sleep(CHILD_POLL_INTERVAL),
                    Err(error) => {
                        diagnostics.push(NativeDiagnostic::new(
                            DiagnosticStage::ProcessWait,
                            "reap PTY child",
                            "io",
                            None,
                            &error.to_string(),
                        ));
                        break;
                    }
                }
            }
        }
        drain_stop.store(true, Ordering::Release);
        let input_stats = registry.detach_pty(&plan.execution_generation);
        let reader_result = reader_task.join().unwrap_or_else(|_| ReaderResult {
            error: Some(NativeDiagnostic::new(
                DiagnosticStage::OutputRead,
                "read PTY",
                "application",
                None,
                "PTY reader panicked; captured output is incomplete",
            )),
            ..Default::default()
        });
        if let Some(error) = &reader_result.error {
            diagnostics.push(error.clone());
        }
        if let Some(signal) = status.as_ref().and_then(|value| value.signal()) {
            diagnostics.push(NativeDiagnostic::new(
                DiagnosticStage::ProcessWait,
                "PTY signal termination",
                "posix_signal",
                None,
                signal,
            ));
        }
        let exit_status = status.as_ref().map(|value| {
            if value.signal().is_some() {
                -1
            } else {
                value.exit_code().min(i32::MAX as u32) as i32
            }
        });
        let closed = PtyStreamClosed {
            stream_id,
            execution_generation: plan.execution_generation.clone(),
            session_target_id: opened.session_target_id,
            registration_generation,
            worker_incarnation,
            exit_status,
            reason: close_reason,
            input_frames: input_stats.frames,
            input_bytes: input_stats.bytes,
            output_bytes: reader_result.total_bytes,
        };
        debug_assert!(closed.validate().is_ok());
        // Deliver the terminal close event reliably; the local relay drains
        // `live_rx` with a bounded timeout and drops it on transport failure.
        let _ = live_tx.blocking_send(WorkerToService::ExecPtyClosed(closed));

        let mut outcome = finish_stopped_result(
            status
                .as_ref()
                .filter(|value| value.signal().is_none())
                .map(|value| value.exit_code().min(i32::MAX as u32) as i32),
            status.as_ref().and_then(|value| value.signal()),
            close_reason,
            started.elapsed(),
            &reader_result.retained,
            reader_result.overflowed || reader_result.error.is_some(),
            result_cap,
        );
        if let AgentOutcome::Ok(OperationOutput::Exec(output)) = &mut outcome {
            if !diagnostics.is_empty() && output.failure.is_none() {
                output.failure = Some(agent_error(
                    AgentErrorKind::Internal,
                    "PTY output or process completion reported an error; inspect diagnostics"
                        .into(),
                ));
            }
            output.diagnostics.extend(diagnostics);
            if prepared.is_some() && output.failure.is_some() {
                if let ExecOutputStreams::PtyCombined { terminal, .. } = &output.streams
                    && let Some(hint) = crate::worker::exec_sandbox::unavailable_program_hint(
                        output.exit_code,
                        terminal,
                    )
                {
                    output.diagnostics.push(hint);
                }
                if let Some(hint) = crate::worker::exec_sandbox::empty_write_roots_hint(&plan) {
                    output.diagnostics.push(hint);
                }
            }
        }
        drop(prepared);
        outcome
    }

    #[derive(Default)]
    struct ReaderResult {
        error: Option<NativeDiagnostic>,
        retained: Vec<u8>,
        total_bytes: u64,
        overflowed: bool,
    }

    fn send_live_frame(
        live_tx: &mpsc::Sender<WorkerToService>,
        message: WorkerToService,
        drain_stop: &std::sync::atomic::AtomicBool,
        drain_deadline: &mut Option<Instant>,
        send_timeout: Duration,
    ) -> Result<(), u8> {
        let mut pending = match live_tx.try_send(message) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(STREAM_CLOSED),
            Err(mpsc::error::TrySendError::Full(pending)) => pending,
        };
        let send_deadline = Instant::now() + send_timeout;
        loop {
            let effective_deadline = if drain_stop.load(Ordering::Acquire) {
                let deadline = *drain_deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
                send_deadline.min(deadline)
            } else {
                send_deadline
            };
            let now = Instant::now();
            if now >= effective_deadline {
                return Err(STREAM_SLOW);
            }
            std::thread::sleep(Duration::from_millis(2).min(effective_deadline - now));
            match live_tx.try_send(pending) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(STREAM_CLOSED),
                Err(mpsc::error::TrySendError::Full(message)) => pending = message,
            }
        }
    }

    fn read_output(
        reader: &mut Box<dyn Read + Send>,
        poll_fd: std::os::fd::OwnedFd,
        drain_stop: Arc<std::sync::atomic::AtomicBool>,
        live_tx: mpsc::Sender<WorkerToService>,
        // Identifies the stream; each frame copies it with its own sequence and data.
        frame_header: PtyOutputFrame,
        result_cap: usize,
        stream_state: std::sync::Arc<AtomicU8>,
    ) -> ReaderResult {
        let retain_limit = result_cap.saturating_add(REDACTION_MARGIN);
        let mut result = ReaderResult::default();
        let mut sequence = 0u64;
        let mut chunk = vec![0u8; MAX_PTY_DATA_FRAME_BYTES];
        let mut drain_deadline = None;
        loop {
            if drain_stop.load(Ordering::Acquire) {
                let deadline = drain_deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
                if Instant::now() >= *deadline {
                    result.error = Some(NativeDiagnostic::new(
                        DiagnosticStage::OutputRead,
                        "drain PTY",
                        "timeout",
                        None,
                        "PTY output drain deadline exceeded; retained output is incomplete",
                    ));
                    break;
                }
            }
            match native_io::readable(&poll_fd) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => {
                    result.error = Some(NativeDiagnostic::from_io(
                        DiagnosticStage::OutputRead,
                        "poll PTY",
                        &error,
                    ));
                    break;
                }
            }
            let count = match native_io::read_coalesced(
                &mut **reader,
                std::os::fd::AsRawFd::as_raw_fd(&poll_fd),
                &mut chunk,
            ) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => {
                    result.error = Some(NativeDiagnostic::from_io(
                        DiagnosticStage::OutputRead,
                        "read PTY",
                        &error,
                    ));
                    break;
                }
            };
            result.total_bytes = result.total_bytes.saturating_add(count as u64);
            if result.retained.len() < retain_limit {
                let keep = (retain_limit - result.retained.len()).min(count);
                result.retained.extend_from_slice(&chunk[..keep]);
            }
            result.overflowed |= result.total_bytes > result_cap as u64;
            let frame = PtyOutputFrame {
                sequence,
                data: chunk[..count].to_vec(),
                ..frame_header.clone()
            };
            sequence = match sequence.checked_add(1) {
                Some(next) => next,
                None => {
                    stream_state.store(STREAM_SLOW, Ordering::Release);
                    break;
                }
            };
            match send_live_frame(
                &live_tx,
                WorkerToService::ExecPtyOutput(frame),
                &drain_stop,
                &mut drain_deadline,
                super::LIVE_OUTPUT_SEND_TIMEOUT,
            ) {
                Ok(()) => {}
                Err(STREAM_SLOW) => {
                    log::warn!(
                        "[exec-pty] live output queue is full; stopping generation={} stream={}",
                        frame_header.execution_generation,
                        frame_header.stream_id
                    );
                    stream_state.store(STREAM_SLOW, Ordering::Release);
                    break;
                }
                Err(state) => {
                    stream_state.store(state, Ordering::Release);
                    break;
                }
            }
        }
        result
    }

    /// Whether the child `pid` exited, without reaping it (`WNOWAIT`): the
    /// zombie keeps the PID, and with it the id of the group it leads.
    fn observe_exit(pid: libc::pid_t) -> std::io::Result<bool> {
        // Zeroed so that "no child changed state" reads as `si_pid == 0`.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(unsafe { info.si_pid() } == pid)
    }

    /// Errnos of a group signal that found no live member to signal. Darwin
    /// skips zombies and answers `EPERM` when nothing was signalled, which is
    /// the normal case once the unreaped leader was the last member; a live
    /// member this user may not signal reads the same there.
    const NO_LIVE_MEMBER: &[i32] = if cfg!(target_os = "macos") {
        &[libc::ESRCH, libc::EPERM]
    } else {
        &[libc::ESRCH]
    };

    fn reclaim_group(pgid: libc::pid_t) -> Result<(), NativeDiagnostic> {
        if unsafe { libc::kill(-pgid, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if !error
                .raw_os_error()
                .is_some_and(|errno| NO_LIVE_MEMBER.contains(&errno))
            {
                return Err(NativeDiagnostic::from_io(
                    DiagnosticStage::ProcessCleanup,
                    "kill PTY process group",
                    &error,
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use desk_agent_protocol::exec::{
            ApprovalId, ExecContainmentSnapshot, ExecExecutionBasis, ExecIoMode, ExecRequestId,
            ExecShellKind,
        };
        use desk_agent_protocol::{ExecOutput, ExecOutputStreams, OperationOutput, RiskLevel};

        #[test]
        fn projector_removes_terminal_side_effect_sequences() {
            let input = b"safe\x1b]52;c;c2VjcmV0\x07 text\x1b[31mred\x1b[0m\x1bPignored\x1b\\!";
            assert_eq!(project_terminal_text(input), "safe textred!");
        }

        fn dummy_pty_output(sequence: u64) -> WorkerToService {
            WorkerToService::ExecPtyOutput(PtyOutputFrame {
                stream_id: "s".into(),
                execution_generation: "g".into(),
                session_target_id: "t".into(),
                registration_generation: 1,
                worker_incarnation: 1,
                sequence,
                data: vec![b'x'],
            })
        }

        #[test]
        fn send_live_frame_waits_for_queue_space_and_preserves_order() {
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(dummy_pty_output(0)).unwrap();
            let drain_stop = std::sync::atomic::AtomicBool::new(false);
            let mut drain_deadline = None;
            let consumer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                let first = rx.try_recv().unwrap();
                std::thread::sleep(Duration::from_millis(20));
                let second = rx.try_recv().unwrap();
                (first, second)
            });
            let result = send_live_frame(
                &tx,
                dummy_pty_output(1),
                &drain_stop,
                &mut drain_deadline,
                Duration::from_millis(200),
            );
            assert_eq!(result, Ok(()));
            let (first, second) = consumer.join().unwrap();
            match (first, second) {
                (WorkerToService::ExecPtyOutput(a), WorkerToService::ExecPtyOutput(b)) => {
                    assert_eq!((a.sequence, b.sequence), (0, 1));
                }
                other => panic!("unexpected frames: {other:?}"),
            }
        }

        #[test]
        fn send_live_frame_reports_slow_consumer_after_timeout() {
            let (tx, _rx) = mpsc::channel(1);
            tx.try_send(dummy_pty_output(0)).unwrap();
            let drain_stop = std::sync::atomic::AtomicBool::new(false);
            let mut drain_deadline = None;
            let started = Instant::now();
            let result = send_live_frame(
                &tx,
                dummy_pty_output(1),
                &drain_stop,
                &mut drain_deadline,
                Duration::from_millis(50),
            );
            assert_eq!(result, Err(STREAM_SLOW));
            assert!(started.elapsed() >= Duration::from_millis(45));
        }

        #[tokio::test]
        async fn echo_off_input_is_absent_from_live_and_model_visible_output() {
            let generation = format!("pty-test-{}", uuid::Uuid::new_v4());
            let plan = ExecPlan {
                desktop: None,
                exec_request_id: ExecRequestId("pty-test-request".into()),
                execution_generation: generation.clone(),
                program: "sh".into(),
                argv: vec![
                    "-c".into(),
                    "stty -echo; printf 'READY\\n'; IFS= read -r value; printf 'accepted\\n'"
                        .into(),
                ],
                cwd: None,
                shell: ExecShellKind::Native,
                risk: RiskLevel::Low,
                io_mode: ExecIoMode::Pty {
                    initial_rows: 24,
                    initial_cols: 80,
                },
                execution_basis: ExecExecutionBasis::Template,
                template_id: "pty-test".into(),
                approval_id: ApprovalId("pty-test-approval".into()),
                authorization: Default::default(),
                fingerprint: "pty-test-fingerprint".into(),
                timeout_ms: 5_000,
                max_stdout_bytes: 4096,
                max_stderr_bytes: 4096,
                containment: ExecContainmentSnapshot::default(),
                snapshot_roots: Vec::new(),
                sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
                run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
            };
            let registry = ExecRegistry::new();
            let (cancel, _registration) = registry.register(&generation);
            let (live_tx, mut live_rx) = mpsc::channel(8);
            let task_plan = plan.clone();
            let task_registry = registry.clone();
            let task = tokio::task::spawn_blocking(move || {
                run(
                    task_plan,
                    ExecLaunch::Unrestricted,
                    "pty-test-stream".into(),
                    "pty-test-session".into(),
                    7,
                    11,
                    task_registry,
                    cancel.subscribe(),
                    live_tx,
                    |_| {},
                )
            });

            let canary = b"lcxbox-pty-input-canary-93f1\n";
            let mut live_output = Vec::new();
            let opened = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match live_rx.recv().await.expect("PTY event stream closed") {
                        WorkerToService::ExecPtyOpened(opened) => break opened,
                        WorkerToService::ExecPtyOutput(output) => {
                            live_output.extend_from_slice(&output.data);
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("PTY did not open");

            tokio::time::timeout(Duration::from_secs(3), async {
                while !live_output
                    .windows(b"READY".len())
                    .any(|part| part == b"READY")
                {
                    if let WorkerToService::ExecPtyOutput(output) =
                        live_rx.recv().await.expect("PTY event stream closed")
                    {
                        live_output.extend_from_slice(&output.data);
                    }
                }
            })
            .await
            .expect("PTY command did not disable echo");

            registry
                .write_pty_input(desk_agent_protocol::exec_pty::PtyInputFrame {
                    stream_id: opened.stream_id.clone(),
                    execution_generation: opened.execution_generation.clone(),
                    session_target_id: opened.session_target_id.clone(),
                    registration_generation: opened.registration_generation,
                    worker_incarnation: opened.worker_incarnation,
                    sequence: 0,
                    data: canary.to_vec(),
                })
                .unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match live_rx.recv().await.expect("PTY event stream closed") {
                        WorkerToService::ExecPtyOutput(output) => {
                            live_output.extend_from_slice(&output.data);
                        }
                        WorkerToService::ExecPtyClosed(_) => break,
                        _ => {}
                    }
                }
            })
            .await
            .expect("PTY command did not close");

            let outcome = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .expect("PTY executor did not finish")
                .expect("PTY executor task panicked");
            assert!(
                !live_output
                    .windows(canary.len() - 1)
                    .any(|part| part == &canary[..canary.len() - 1])
            );
            let terminal = match outcome {
                AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                    streams: ExecOutputStreams::PtyCombined { terminal, .. },
                    ..
                })) => terminal,
                other => panic!("expected PTY result, got {other:?}"),
            };
            assert!(terminal.contains("accepted"), "{terminal:?}");
            assert!(!terminal.contains("lcxbox-pty-input-canary-93f1"));
        }

        /// A scratch tree under `/tmp`: the macOS user temporary directory,
        /// where `tempdir()` lands by default, is writable inside the
        /// sandbox and would hide an escaped write.
        struct Scratch {
            _dir: tempfile::TempDir,
            private: std::path::PathBuf,
            root: std::path::PathBuf,
            outside: std::path::PathBuf,
        }

        fn scratch() -> Scratch {
            let dir = tempfile::Builder::new()
                .prefix("exec-pty")
                .tempdir_in("/tmp")
                .unwrap();
            let base = std::fs::canonicalize(dir.path()).unwrap();
            let (private, root, outside) = (
                base.join("private"),
                base.join("root"),
                base.join("outside"),
            );
            for directory in [&private, &root, &outside] {
                std::fs::create_dir(directory).unwrap();
            }
            Scratch {
                _dir: dir,
                private,
                root,
                outside,
            }
        }

        /// The sandboxed launch over `scratch.root`, or `None` where the
        /// host cannot sandbox. A non-root macOS user always can, so there
        /// a missing sandbox fails the test instead of skipping it.
        fn sandboxed_launch(scratch: &Scratch) -> Option<ExecLaunch> {
            use crate::worker::exec_sandbox::{ExecSandbox, sandbox_support};
            let support = sandbox_support();
            if support != desk_agent_protocol::exec::ExecSandboxSupport::Supported {
                assert!(
                    !cfg!(target_os = "macos") || unsafe { libc::geteuid() } == 0,
                    "sandbox-exec must work on macOS: {support:?}"
                );
                eprintln!("command sandbox unavailable here, skipping: {support:?}");
                return None;
            }
            let sandbox = Arc::new(ExecSandbox::start(
                Some(scratch.private.clone()),
                crate::worker::exec_snapshot::ProtectedRoots::default(),
                Vec::new(),
            ));
            let handle = std::fs::File::open(&scratch.root).unwrap();
            let roots = sandbox.check_roots(vec![handle]).unwrap();
            Some(ExecLaunch::SandboxedTerminal { sandbox, roots })
        }

        fn test_plan(script: &str, cwd: Option<&std::path::Path>, timeout_ms: u32) -> ExecPlan {
            ExecPlan {
                desktop: None,
                exec_request_id: ExecRequestId("pty-test-request".into()),
                execution_generation: format!("pty-test-{}", uuid::Uuid::new_v4()),
                program: "/bin/sh".into(),
                argv: vec!["-c".into(), script.into()],
                cwd: cwd.map(|path| path.to_str().unwrap().to_owned()),
                shell: ExecShellKind::Native,
                risk: RiskLevel::Low,
                io_mode: ExecIoMode::Pty {
                    initial_rows: 24,
                    initial_cols: 80,
                },
                execution_basis: ExecExecutionBasis::Template,
                template_id: "pty-test".into(),
                approval_id: ApprovalId("pty-test-approval".into()),
                authorization: Default::default(),
                fingerprint: "pty-test-fingerprint".into(),
                timeout_ms,
                max_stdout_bytes: 4096,
                max_stderr_bytes: 4096,
                containment: ExecContainmentSnapshot::default(),
                snapshot_roots: Vec::new(),
                sandbox_mode: desk_agent_protocol::exec::ExecSandboxMode::Unrestricted,
                run_mode: desk_agent_protocol::exec::ExecRunMode::Foreground,
            }
        }

        /// One running executor, driven the way the session worker drives
        /// it: live frames are drained continuously, input and resize go
        /// through the registry.
        struct Session {
            registry: ExecRegistry,
            generation: String,
            _registration: crate::worker::exec_registry::ExecRegistration,
            live_rx: mpsc::Receiver<WorkerToService>,
            reports: std::sync::mpsc::Receiver<ExecSpawnReport>,
            task: tokio::task::JoinHandle<AgentOutcome>,
            opened: Option<PtyStreamOpened>,
            output: Vec<u8>,
            /// Sequence and length of every live output frame, in order.
            frames: Vec<(u64, usize)>,
            closed: Vec<PtyStreamClosed>,
            sequence: u64,
        }

        impl Session {
            fn start(plan: ExecPlan, launch: ExecLaunch) -> Self {
                let registry = ExecRegistry::new();
                let generation = plan.execution_generation.clone();
                let (cancel, registration) = registry.register(&generation);
                let (live_tx, live_rx) = mpsc::channel(8);
                let (report_tx, reports) = std::sync::mpsc::channel();
                let task_registry = registry.clone();
                let task = tokio::task::spawn_blocking(move || {
                    run(
                        plan,
                        launch,
                        "pty-test-stream".into(),
                        "pty-test-session".into(),
                        7,
                        11,
                        task_registry,
                        cancel.subscribe(),
                        live_tx,
                        move |report| {
                            let _ = report_tx.send(report);
                        },
                    )
                });
                Self {
                    registry,
                    generation,
                    _registration: registration,
                    live_rx,
                    reports,
                    task,
                    opened: None,
                    output: Vec::new(),
                    frames: Vec::new(),
                    closed: Vec::new(),
                    sequence: 0,
                }
            }

            async fn next(&mut self) -> bool {
                match self.live_rx.recv().await {
                    Some(WorkerToService::ExecPtyOpened(opened)) => self.opened = Some(opened),
                    Some(WorkerToService::ExecPtyOutput(output)) => {
                        self.frames.push((output.sequence, output.data.len()));
                        self.output.extend_from_slice(&output.data)
                    }
                    Some(WorkerToService::ExecPtyClosed(closed)) => self.closed.push(closed),
                    Some(_) => {}
                    None => return false,
                }
                true
            }

            async fn wait_for(&mut self, needle: &str) {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !String::from_utf8_lossy(&self.output).contains(needle) {
                        assert!(self.next().await, "PTY stream ended before {needle:?}");
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("no {needle:?} in {:?}", self.output_text()));
            }

            fn output_text(&self) -> String {
                String::from_utf8_lossy(&self.output).into_owned()
            }

            fn opened(&self) -> &PtyStreamOpened {
                self.opened.as_ref().expect("PTY not opened")
            }

            fn input(&mut self, data: &[u8]) {
                let opened = self.opened().clone();
                self.registry
                    .write_pty_input(desk_agent_protocol::exec_pty::PtyInputFrame {
                        stream_id: opened.stream_id,
                        execution_generation: opened.execution_generation,
                        session_target_id: opened.session_target_id,
                        registration_generation: opened.registration_generation,
                        worker_incarnation: opened.worker_incarnation,
                        sequence: self.sequence,
                        data: data.to_vec(),
                    })
                    .unwrap();
                self.sequence += 1;
            }

            fn resize(&mut self, rows: u16, cols: u16) {
                let opened = self.opened().clone();
                self.registry
                    .resize_pty(desk_agent_protocol::exec_pty::PtyResizeFrame {
                        stream_id: opened.stream_id,
                        execution_generation: opened.execution_generation,
                        session_target_id: opened.session_target_id,
                        registration_generation: opened.registration_generation,
                        worker_incarnation: opened.worker_incarnation,
                        sequence: self.sequence,
                        rows,
                        cols,
                    })
                    .unwrap();
                self.sequence += 1;
            }

            fn cancel(&self) {
                assert!(self.registry.cancel(&self.generation));
            }

            fn started_identity(&self) -> Option<String> {
                match self.reports.try_recv() {
                    Ok(ExecSpawnReport::Started {
                        containment_identity,
                    }) => containment_identity,
                    other => panic!("expected a started report, got {other:?}"),
                }
            }

            /// Drain to the end of the stream and return the receipt.
            async fn finish(mut self) -> (ExecOutput, Self) {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while self.next().await {}
                })
                .await
                .expect("PTY stream did not end");
                let outcome = tokio::time::timeout(Duration::from_secs(5), &mut self.task)
                    .await
                    .expect("PTY executor did not finish")
                    .expect("PTY executor task panicked");
                match outcome {
                    AgentOutcome::Ok(OperationOutput::Exec(output)) => (output, self),
                    other => panic!("expected a PTY receipt, got {other:?}"),
                }
            }
        }

        fn terminal(output: &ExecOutput) -> &str {
            match &output.streams {
                ExecOutputStreams::PtyCombined { terminal, .. } => terminal,
                other => panic!("expected combined PTY output, got {other:?}"),
            }
        }

        fn read_pid(path: &std::path::Path) -> libc::pid_t {
            std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
                .trim()
                .parse()
                .unwrap()
        }

        /// Whether `pid` is gone; a killed orphan may stay a zombie until
        /// its new parent reaped it.
        async fn gone(pid: libc::pid_t) -> bool {
            for _ in 0..100 {
                if unsafe { libc::kill(pid, 0) } != 0 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        }

        #[tokio::test]
        async fn a_finished_command_returns_its_output_and_status() {
            let session = Session::start(
                test_plan("printf 'first\\n'; printf 'last-line\\n'", None, 5_000),
                ExecLaunch::Unrestricted,
            );
            let (output, _) = session.finish().await;
            assert_eq!(output.exit_code, Some(0));
            assert!(output.failure.is_none(), "{:?}", output.failure);
            assert!(output.diagnostics.is_empty(), "{:?}", output.diagnostics);
            assert!(
                terminal(&output).trim_end().ends_with("last-line"),
                "{output:?}"
            );
        }

        /// A burst of short writes is read as few large frames, so it fits
        /// the bounded live queue and arrives complete and in order.
        #[tokio::test]
        async fn a_burst_of_small_writes_arrives_complete() {
            const LINES: usize = 20_000;
            let session = Session::start(
                test_plan(
                    &format!("i=0; while [ $i -lt {LINES} ]; do echo l$i; i=$((i+1)); done"),
                    None,
                    30_000,
                ),
                ExecLaunch::Unrestricted,
            );
            let (output, session) = session.finish().await;
            let expected = (0..LINES).map(|i| format!("l{i}\r\n")).collect::<String>();
            assert!(output.failure.is_none(), "{:?}", output.failure);
            assert_eq!(output.exit_code, Some(0));
            assert!(
                session.output == expected.as_bytes(),
                "live output differs: {} of {} bytes",
                session.output.len(),
                expected.len()
            );
            for (index, (sequence, length)) in session.frames.iter().enumerate() {
                assert_eq!(*sequence, index as u64);
                assert!(*length > 0 && *length <= MAX_PTY_DATA_FRAME_BYTES);
            }
            let [closed] = session.closed.as_slice() else {
                panic!("expected one close, got {:?}", session.closed)
            };
            assert_eq!(closed.reason, PtyCloseReason::Exited);
            assert_eq!(closed.output_bytes, expected.len() as u64);
            // The receipt keeps a budgeted prefix of the same output.
            let ExecOutputStreams::PtyCombined {
                terminal,
                truncated,
            } = &output.streams
            else {
                panic!("expected combined PTY output")
            };
            assert!(*truncated);
            assert!(terminal.starts_with("l0\r\nl1\r\n"), "{terminal:?}");
            assert!(expected.starts_with(terminal.as_str()), "{terminal:?}");
        }

        #[tokio::test]
        async fn input_reaches_the_command() {
            let mut session = Session::start(
                test_plan(
                    "printf 'READY\\n'; IFS= read -r value; printf 'got:%s\\n' \"$value\"",
                    None,
                    5_000,
                ),
                ExecLaunch::Unrestricted,
            );
            session.wait_for("READY").await;
            session.input(b"hello\n");
            let (output, _) = session.finish().await;
            assert!(terminal(&output).contains("got:hello"), "{output:?}");
            assert_eq!(output.exit_code, Some(0));
        }

        #[tokio::test]
        async fn a_resize_reaches_the_command() {
            let mut session = Session::start(
                test_plan(
                    "printf 'READY\\n'; IFS= read -r _; printf 'size:%s\\n' \"$(stty size)\"",
                    None,
                    5_000,
                ),
                ExecLaunch::Unrestricted,
            );
            session.wait_for("READY").await;
            session.resize(40, 100);
            session.input(b"\n");
            let (output, _) = session.finish().await;
            assert!(terminal(&output).contains("size:40 100"), "{output:?}");
        }

        #[derive(Clone, Copy, Debug)]
        enum Ending {
            LeaderExits,
            Cancelled,
            TimedOut,
        }

        /// A helper that ignores `SIGHUP` stays in the command's initial
        /// process group; however the command ends, the executor reclaims
        /// it with the group.
        async fn background_helper_is_reclaimed(ending: Ending, sandboxed: bool) {
            let scratch = scratch();
            let launch = if sandboxed {
                match sandboxed_launch(&scratch) {
                    Some(launch) => launch,
                    None => return,
                }
            } else {
                ExecLaunch::Unrestricted
            };
            // The helper reports itself before the leader goes on, so it is
            // alive when the leader exits or is stopped.
            let spawn_helper =
                "(trap '' HUP; exec sleep 30) & echo $! > helper.pid; echo $$ > leader.pid;";
            let (script, timeout_ms) = match ending {
                // Keep the leader alive until the test observes the group.
                // Otherwise cleanup can finish before getpgid is called.
                Ending::LeaderExits => (
                    format!("{spawn_helper} printf 'READY\\n'; read -r done"),
                    5_000,
                ),
                Ending::Cancelled | Ending::TimedOut => (
                    format!("{spawn_helper} printf 'READY\\n'; sleep 30"),
                    if matches!(ending, Ending::TimedOut) {
                        1_500
                    } else {
                        30_000
                    },
                ),
            };
            let mut plan = test_plan(&script, Some(&scratch.root), timeout_ms);
            if sandboxed {
                plan.sandbox_mode = desk_agent_protocol::exec::ExecSandboxMode::Sandboxed;
            }
            let mut session = Session::start(plan, launch);
            session.wait_for("READY").await;
            let helper = read_pid(&scratch.root.join("helper.pid"));
            let leader = read_pid(&scratch.root.join("leader.pid"));
            assert_eq!(unsafe { libc::getpgid(helper) }, leader, "{ending:?}");
            if matches!(ending, Ending::LeaderExits) {
                session.input(b"\n");
            }
            if matches!(ending, Ending::Cancelled) {
                session.cancel();
            }
            let (output, session) = session.finish().await;
            assert_eq!(
                session.started_identity(),
                Some(format!("pgid:{leader}")),
                "{ending:?}"
            );
            assert!(
                gone(helper).await,
                "{ending:?} sandboxed={sandboxed}: helper survived"
            );
            match ending {
                Ending::LeaderExits => {
                    assert_eq!(output.exit_code, Some(0), "{output:?}");
                    assert!(output.failure.is_none(), "{output:?}");
                }
                Ending::Cancelled => assert_eq!(
                    output.failure.as_ref().map(|failure| failure.kind),
                    Some(AgentErrorKind::Cancelled),
                    "{output:?}"
                ),
                Ending::TimedOut => assert_eq!(
                    output.failure.as_ref().map(|failure| failure.kind),
                    Some(AgentErrorKind::Timeout),
                    "{output:?}"
                ),
            }
        }

        #[tokio::test]
        async fn the_initial_group_is_reclaimed_after_the_leader_exited() {
            background_helper_is_reclaimed(Ending::LeaderExits, false).await;
            background_helper_is_reclaimed(Ending::LeaderExits, true).await;
        }

        #[tokio::test]
        async fn the_initial_group_is_reclaimed_on_cancel() {
            background_helper_is_reclaimed(Ending::Cancelled, false).await;
            background_helper_is_reclaimed(Ending::Cancelled, true).await;
        }

        #[tokio::test]
        async fn the_initial_group_is_reclaimed_on_timeout() {
            background_helper_is_reclaimed(Ending::TimedOut, false).await;
            background_helper_is_reclaimed(Ending::TimedOut, true).await;
        }

        /// Observing the leader's exit leaves it unreaped, so its PID (the
        /// group id) stays taken until the group signal was sent.
        #[test]
        fn observing_an_exit_keeps_the_leader_unreaped() {
            let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
            let pid = child.id() as libc::pid_t;
            let mut exited = false;
            for _ in 0..200 {
                if observe_exit(pid).unwrap() {
                    exited = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(exited);
            assert!(observe_exit(pid).unwrap(), "still observable: not reaped");
            assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the zombie keeps its PID");
            assert!(child.wait().unwrap().success(), "the status is still there");
        }

        /// A sandboxed PTY command writes its root, its own terminal and its
        /// temporary directory but nothing outside the root; the executor
        /// itself stays unrestricted.
        #[tokio::test]
        async fn a_sandboxed_pty_command_is_restricted_to_its_root_and_terminal() {
            let scratch = scratch();
            let Some(launch) = sandboxed_launch(&scratch) else {
                return;
            };
            let script = format!(
                "printf in > in.txt; (printf x > '{}/escape' 2>/dev/null && echo escaped || echo denied); \
                 (printf y > \"$(tty)\" && echo tty-ok); (printf t > \"$TMPDIR/t\" && echo tmp-ok); \
                 echo \"tmp=$TMPDIR\"",
                scratch.outside.display()
            );
            let mut plan = test_plan(&script, Some(&scratch.root), 5_000);
            plan.sandbox_mode = desk_agent_protocol::exec::ExecSandboxMode::Sandboxed;
            let (output, _) = Session::start(plan, launch).finish().await;
            let terminal = terminal(&output);
            assert!(terminal.contains("denied"), "{terminal:?}");
            assert!(!terminal.contains("escaped"), "{terminal:?}");
            assert!(terminal.contains("tty-ok"), "{terminal:?}");
            assert!(terminal.contains("tmp-ok"), "{terminal:?}");
            assert!(
                terminal.contains(&format!(
                    "tmp={}",
                    scratch.private.join("exec-tmp").display()
                )),
                "{terminal:?}"
            );
            assert!(scratch.root.join("in.txt").exists());
            assert!(!scratch.outside.join("escape").exists());
            std::fs::write(scratch.outside.join("worker.txt"), "ok").unwrap();
        }

        /// A session worker never runs an elevation wrapper, whatever the
        /// launch: nothing starts and no terminal opens.
        #[tokio::test]
        async fn an_elevation_wrapper_is_refused_before_anything_starts() {
            let mut plan = test_plan("", None, 5_000);
            plan.program = "sudo".into();
            plan.argv = vec!["/usr/bin/true".into()];
            let mut session = Session::start(plan, ExecLaunch::Unrestricted);
            let outcome = tokio::time::timeout(Duration::from_secs(5), &mut session.task)
                .await
                .unwrap()
                .unwrap();
            match outcome {
                AgentOutcome::Err(error) => assert_eq!(error.message, ELEVATION_REFUSED),
                other => panic!("expected a refusal, got {other:?}"),
            }
            match session.reports.try_recv() {
                Ok(ExecSpawnReport::Failed { reason }) => assert_eq!(reason, ELEVATION_REFUSED),
                other => panic!("expected a failed spawn report, got {other:?}"),
            }
            assert!(!session.next().await, "no frame is sent");
            assert!(session.opened.is_none());
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use desk_agent_protocol::exec::ExecPlan;
    use desk_agent_protocol::{AgentErrorKind, AgentOutcome};
    use desk_ipc_protocol::message::{ExecSpawnReport, WorkerToService};
    use tokio::sync::{mpsc, watch};

    use crate::worker::exec_pty::agent_error;
    use crate::worker::exec_registry::ExecRegistry;
    use crate::worker::exec_sandbox::ExecLaunch;

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        _plan: ExecPlan,
        _launch: ExecLaunch,
        _stream_id: String,
        _session_target_id: String,
        _registration_generation: u64,
        _worker_incarnation: u64,
        _registry: ExecRegistry,
        _cancel: watch::Receiver<bool>,
        _live_tx: mpsc::Sender<WorkerToService>,
        on_spawn: impl FnOnce(ExecSpawnReport),
    ) -> AgentOutcome {
        on_spawn(ExecSpawnReport::Failed {
            reason: "AI exec PTY is not available on this platform".to_string(),
        });
        AgentOutcome::Err(agent_error(
            AgentErrorKind::InvalidInput,
            "AI exec PTY is not available on this platform".to_string(),
        ))
    }
}
