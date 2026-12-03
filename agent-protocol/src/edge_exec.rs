//! Central edge-execution wire payloads (central signaling ↔ desk-server daemon).
//!
//! The central signaling host is the policy decision point (PDP): it classifies
//! the agent's confirmed command, obtains the approval, and seals an
//! [`crate::exec::ExecPlan`] for the target device, then ships it to the desk
//! server over `EdgeExecRequest` wrapped in an
//! [`crate::authz::AuthorizedControlPayload`]. The daemon is the policy
//! enforcement point (PEP): it independently re-validates the plan (authz,
//! blocklist, template classification, fingerprint, `risk <= max_risk`) before
//! handing the argv to the worker.
//!
//! The reply rides `EdgeExecResult` carrying a structured
//! [`EdgeExecDisposition`] rather than a bare [`AgentOutcome`]. The structured
//! variants let the central host decide the terminal status **without parsing an
//! `AgentErrorKind` or a message string**: only `RejectedBeforeDispatch` /
//! `DispatchFailedBeforeWorker` prove the change was *not* executed, so a
//! mutating plan that ends in `ExecutionStateUnknown` (or yields no result at
//! all) is never reported as a clean failure.
//!
//! These wire types only carry the per-attempt correlation `request_id`; the
//! central host settles its pending attempt by that id. No execution id is on
//! the wire.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::exec::ExecPlan;
use crate::{AgentError, AgentErrorKind, AgentOutcome, ExecInput};

/// Central → daemon (`EdgeExecRequest`): the sealed [`ExecPlan`] plus the
/// source-specific context the daemon PEP needs to re-validate it. Wrapped in an
/// [`crate::authz::AuthorizedControlPayload`] on the wire.
///
/// The `source` tag is **required**: a frame without it, with an unknown tag, or
/// an `Agentic` frame missing `validation_input` is rejected. There is no bare
/// `ExecPlan` form; the agentic edge sender always emits the tagged variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum EdgeExecRequestPayload {
    /// Agentic confirmed execution. The plan was sealed from a per-turn
    /// classification of `validation_input` (a built-in **or** operator template,
    /// clamped per-turn limits + the input's cwd). The daemon re-runs the same classifier over `validation_input`
    /// to reproduce the plan field-for-field.
    ///
    /// `validation_input` is a **daemon-only validation envelope**: it is used to
    /// re-derive the argv and then discarded — it is never forwarded to the worker,
    /// preserving the "worker never sees the command string" invariant (only the
    /// frozen [`ExecPlan`] argv reaches the worker).
    Agentic {
        plan: ExecPlan,
        validation_input: ExecInput,
        /// Control-end connection whose immutable host-side session binding
        /// anchors this Agent task. The central brain treats this as opaque;
        /// only the edge daemon resolves it through its own connection-to-session
        /// table. Missing keeps the 0/1/N behavior for older callers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_connection_id: Option<String>,
        /// Volatile live-carrier handle for `io_mode=pty`. It is minted by the
        /// central WebSocket endpoint, consumed by the approval, and meaningful
        /// only on the exact signaling link carrying this request. Required for
        /// PTY and forbidden for non-interactive execution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        carrier_id: Option<String>,
        /// Values of the owner secrets the plan's script references as
        /// `<secret:REF>`, keyed by reference. Only the central host fills it,
        /// for the one released dispatch frame; the device substitutes them
        /// through environment variables.
        #[serde(default, skip_serializing_if = "SecretValues::is_empty")]
        secrets: SecretValues,
    },
}

/// Owner secret values keyed by reference. Serialized as a plain map; `Debug`
/// prints only the references.
#[derive(
    Clone,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    wincode::SchemaWrite,
    wincode::SchemaRead,
    ToSchema,
)]
#[serde(transparent)]
pub struct SecretValues(pub std::collections::BTreeMap<String, String>);

impl SecretValues {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for SecretValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl EdgeExecRequestPayload {
    /// The sealed plan, regardless of source.
    pub fn plan(&self) -> &ExecPlan {
        match self {
            EdgeExecRequestPayload::Agentic { plan, .. } => plan,
        }
    }

    /// Consume the envelope, yielding the sealed plan and dropping any daemon-only
    /// validation context (the `validation_input`). The single place the plan is
    /// extracted for worker dispatch, so the validation envelope can never leak
    /// past the PEP.
    pub fn into_plan(self) -> ExecPlan {
        match self {
            EdgeExecRequestPayload::Agentic { plan, .. } => plan,
        }
    }

    pub fn session_connection_id(&self) -> Option<&str> {
        match self {
            EdgeExecRequestPayload::Agentic {
                session_connection_id,
                ..
            } => session_connection_id.as_deref(),
        }
    }

    pub fn carrier_id(&self) -> Option<&str> {
        match self {
            EdgeExecRequestPayload::Agentic { carrier_id, .. } => carrier_id.as_deref(),
        }
    }

    pub fn secrets(&self) -> &SecretValues {
        match self {
            EdgeExecRequestPayload::Agentic { secrets, .. } => secrets,
        }
    }
}

/// Daemon → central host: the structured outcome class for one edge execution
/// attempt. Drives the central host's terminal-status mapping directly; the central host
/// never inspects `AgentErrorKind` or a message string to decide whether the
/// change ran.
///
/// - [`EdgeExecDisposition::RejectedBeforeDispatch`]: the daemon PEP rejected
///   the plan (authz/blocklist/whitelist/fingerprint/max_risk) **before** any
///   handoff to the worker — the change definitely did not run → `denied`.
/// - [`EdgeExecDisposition::DispatchFailedBeforeWorker`]: the daemon accepted
///   the plan but could not hand it to the worker (worker offline / IPC send
///   failed) **before** execution started — the change definitely did not run →
///   `failed` / `offline`.
/// - [`EdgeExecDisposition::Executed`]: the worker ran the plan to completion;
///   the wrapped [`AgentOutcome`] carries the exit code / per-call error.
/// - [`EdgeExecDisposition::ExecutionStateUnknown`]: the plan was handed to the
///   worker but the result is unknown (the daemon lost the worker mid-flight).
///   A mutating plan in this state is held for review, never reported as failed.
// Wire enum: variants stay inline so serde, wincode and OpenAPI shapes are unchanged.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EdgeExecDisposition {
    /// PEP refused the plan before any worker handoff. Change did not run.
    RejectedBeforeDispatch {
        /// Structured failure preserved across the edge and manager routing hops.
        error: AgentError,
    },
    /// The host is at its own concurrency ceiling. Change did **not** run, and
    /// unlike a policy rejection this will succeed later — the caller should retry
    /// rather than treat the target as settled.
    HostAtCapacity {
        /// Retryable capacity failure.
        error: AgentError,
    },
    /// Plan accepted but could not be handed to the worker. Change did not run.
    DispatchFailedBeforeWorker {
        /// Worker/session/transport failure that happened before execution.
        error: AgentError,
    },
    /// Worker ran the plan to completion.
    Executed {
        /// The execution result (exit code / per-call error).
        outcome: AgentOutcome,
    },
    /// Handed to the worker but the result is unknown (worker lost mid-flight).
    ExecutionStateUnknown {
        /// Model-safe reason describing why the result is unknown.
        reason: String,
    },
}

impl EdgeExecDisposition {
    /// Construct a model-safe pre-dispatch error with no business-code mapping.
    pub fn safe_error(
        kind: AgentErrorKind,
        message: impl Into<String>,
        retryable: bool,
    ) -> AgentError {
        AgentError {
            kind,
            message: message.into(),
            retryable,
            safe_for_model: true,
            error_code: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Whether this disposition *proves* the change was not executed. Only the
    /// pre-dispatch variants do; `Executed` ran and `ExecutionStateUnknown` is, by
    /// definition, uncertain.
    pub fn proves_not_executed(&self) -> bool {
        matches!(
            self,
            EdgeExecDisposition::RejectedBeforeDispatch { .. }
                | EdgeExecDisposition::DispatchFailedBeforeWorker { .. }
                | EdgeExecDisposition::HostAtCapacity { .. }
        )
    }

    /// The model-facing explanation of [`Self::outcome_unavailable`].
    pub const OUTCOME_UNAVAILABLE_MESSAGE: &'static str = "The device restarted or reconnected, so this command's result can no longer be obtained. It may or may not have run. Check the actual state on the device before running it again.";

    /// The model-facing explanation of [`Self::outcome_lost_with_worker`].
    pub const OUTCOME_LOST_WITH_WORKER_MESSAGE: &'static str = "The device process that ran this command exited, so its result can no longer be obtained. The command may still be running or may have finished. Check the actual state on the device before running it again.";

    /// A command that started but whose result the host can no longer give: a
    /// settled answer that reads as an unknown outcome, never as a success or a
    /// failure. Hosts store it like any executed result, so every consumer
    /// settles the task.
    pub fn outcome_unavailable() -> Self {
        Self::started_outcome_unknown(Self::OUTCOME_UNAVAILABLE_MESSAGE)
    }

    /// A command whose session worker exited while it ran: the device is still
    /// online, but the process that would have reported the result is gone.
    /// Settles like [`Self::outcome_unavailable`].
    pub fn outcome_lost_with_worker() -> Self {
        Self::started_outcome_unknown(Self::OUTCOME_LOST_WITH_WORKER_MESSAGE)
    }

    fn started_outcome_unknown(message: &'static str) -> Self {
        EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(crate::OperationOutput::Exec(crate::ExecOutput {
                started: true,
                exit_code: None,
                termination_signal: None,
                failure: Some(AgentError {
                    kind: AgentErrorKind::TransportError,
                    message: message.into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }),
                diagnostics: Vec::new(),
                streams: crate::ExecOutputStreams::Split {
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 0,
                redactions: Vec::new(),
                file_changes: None,
            })),
        }
    }

    /// The settled disposition a host's reply proves for a background command,
    /// or `None` while it may still report. `connection_changed`: the reply came
    /// over another connection than the dispatch, so a dispatch frame that was
    /// never recorded can no longer arrive and the host's silence is final.
    pub fn settle_from_host_reply(
        reply: &crate::exec_lifecycle::ExecStateReplyPayload,
        connection_changed: bool,
    ) -> Option<Self> {
        use crate::exec_lifecycle::ExecState;
        match reply.state {
            ExecState::Terminal | ExecState::SpawnFailed => {
                Some(match Self::from_reconciled_state(reply) {
                    // A terminal result that aged out of the ledger is as final
                    // as a lost one.
                    EdgeExecDisposition::ExecutionStateUnknown { .. } => {
                        Self::outcome_unavailable()
                    }
                    settled => settled,
                })
            }
            ExecState::Indeterminate => Some(Self::outcome_unavailable()),
            ExecState::Unknown if connection_changed => Some(Self::outcome_unavailable()),
            ExecState::Unknown | ExecState::Reserved | ExecState::Running => None,
        }
    }

    /// Turn the host's authoritative view of a dispatch into a disposition, for an
    /// upstream whose live result never arrived (the wait elapsed, or the frame
    /// was lost). This is the move from *guessing* to *asking*: a bare timeout used
    /// to be reported as [`Self::ExecutionStateUnknown`] whether or not the command
    /// had run, and here the host — the only party that knows — decides instead.
    ///
    /// The mapping:
    /// - [`ExecState::Terminal`] with its stored result → replay it verbatim as
    ///   [`Self::Executed`]. A terminal state whose result has aged out of the
    ///   ledger is still genuinely uncertain to the upstream, so it stays unknown.
    /// - [`ExecState::SpawnFailed`] proves that native execution never started.
    /// - [`ExecState::Unknown`] has no settled evidence: a missing ledger entry
    ///   cannot prove that an earlier dispatch did not run.
    /// - [`ExecState::Indeterminate`] → the host lost track of it across a crash;
    ///   this is the one truly-unknown case the whole design narrows down to.
    /// - [`ExecState::Reserved`] / [`ExecState::Running`] → still in flight, so the
    ///   upstream has no settled answer to adopt yet: unknown, and it may ask again.
    pub fn from_reconciled_state(reply: &crate::exec_lifecycle::ExecStateReplyPayload) -> Self {
        use crate::exec_lifecycle::ExecState;
        match reply.state {
            ExecState::Terminal => match reply
                .result_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<AgentOutcome>(json).ok())
            {
                Some(outcome) => EdgeExecDisposition::Executed { outcome },
                // Terminal, but the result is no longer holdable (aged out, or
                // unreadable): the upstream cannot recover the answer, so it is
                // honestly uncertain rather than reported as a specific outcome.
                None => EdgeExecDisposition::ExecutionStateUnknown {
                    reason: "the host finished this command but no longer holds its result".into(),
                },
            },
            ExecState::SpawnFailed => EdgeExecDisposition::DispatchFailedBeforeWorker {
                error: Self::safe_error(
                    AgentErrorKind::SessionUnavailable,
                    reply
                        .detail
                        .clone()
                        .unwrap_or_else(|| "the command failed to start on the host".into()),
                    true,
                ),
            },
            ExecState::Unknown => EdgeExecDisposition::ExecutionStateUnknown {
                reason: "the host has no retained record of this command's execution".into(),
            },
            ExecState::Indeterminate => EdgeExecDisposition::ExecutionStateUnknown {
                reason: reply.detail.clone().unwrap_or_else(|| {
                    "the host lost track of this command across a restart".into()
                }),
            },
            ExecState::Reserved | ExecState::Running => {
                EdgeExecDisposition::ExecutionStateUnknown {
                    reason: "the command is still running on the host".into(),
                }
            }
        }
    }
}

/// Daemon → manager reply for a `EdgeExecRequest`, correlated by the
/// per-attempt `request_id` the manager minted before sending. The manager's
/// pending store is bound to the originating edge connection, so a stray result
/// from another connection is dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EdgeExecResultPayload {
    /// The per-attempt correlation id echoed back from the originating request.
    pub request_id: String,
    /// Structured outcome class driving the manager's terminal-status mapping.
    pub disposition: EdgeExecDisposition,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentError, AgentErrorKind, ExecOutput, ExecOutputStreams, OperationOutput};

    fn executed_ok() -> EdgeExecDisposition {
        EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
                started: true,
                termination_signal: None,
                failure: None,
                diagnostics: vec![],
                exit_code: Some(0),
                streams: ExecOutputStreams::Split {
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_total_bytes: 0,
                    stderr_total_bytes: 0,
                },
                duration_ms: 1,
                redactions: vec![],
                file_changes: None,
            })),
        }
    }

    #[test]
    fn pre_dispatch_variants_prove_not_executed() {
        assert!(
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::RiskBlocked,
                    "blocklist",
                    false,
                ),
            }
            .proves_not_executed()
        );
        assert!(
            EdgeExecDisposition::DispatchFailedBeforeWorker {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::SessionUnavailable,
                    "worker offline",
                    true,
                ),
            }
            .proves_not_executed()
        );
    }

    fn ok_outcome_json() -> String {
        serde_json::to_string(&AgentOutcome::Ok(OperationOutput::Exec(ExecOutput {
            started: true,
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            exit_code: Some(0),
            streams: ExecOutputStreams::Split {
                stdout: "done".into(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_total_bytes: 0,
                stderr_total_bytes: 0,
            },
            duration_ms: 5,
            redactions: vec![],
            file_changes: None,
        })))
        .unwrap()
    }

    fn state_reply(
        state: crate::exec_lifecycle::ExecState,
        result_json: Option<String>,
    ) -> crate::exec_lifecycle::ExecStateReplyPayload {
        crate::exec_lifecycle::ExecStateReplyPayload {
            execution_generation: "gen-1".into(),
            state,
            containment_identity: None,
            running_ms: None,
            detail: None,
            result_json,
            output_tail: None,
        }
    }

    /// A background command settles once its host can no longer report it. The
    /// lost result reads as an unknown outcome, never as success or failure.
    #[test]
    fn a_host_reply_settles_a_background_command_only_when_it_is_final() {
        use crate::exec_lifecycle::ExecState;
        let unavailable = |disposition: Option<EdgeExecDisposition>| match disposition {
            Some(EdgeExecDisposition::Executed {
                outcome: AgentOutcome::Ok(OperationOutput::Exec(output)),
            }) => output.outcome_unknown() && !output.succeeded(),
            _ => false,
        };
        let settle = |state, result, changed| {
            EdgeExecDisposition::settle_from_host_reply(&state_reply(state, result), changed)
        };
        assert!(matches!(
            settle(ExecState::Terminal, Some(ok_outcome_json()), false),
            Some(EdgeExecDisposition::Executed {
                outcome: AgentOutcome::Ok(_)
            })
        ));
        assert!(unavailable(settle(ExecState::Terminal, None, false)));
        assert!(unavailable(settle(ExecState::Indeterminate, None, false)));
        assert!(unavailable(settle(ExecState::Unknown, None, true)));
        assert!(settle(ExecState::Unknown, None, false).is_none());
        assert!(settle(ExecState::Running, None, true).is_none());
        assert!(settle(ExecState::Reserved, None, true).is_none());
        assert!(matches!(
            settle(ExecState::SpawnFailed, None, true),
            Some(EdgeExecDisposition::DispatchFailedBeforeWorker { .. })
        ));
    }

    /// A terminal state replays the host's stored result verbatim, so an upstream
    /// that lost the live result frame recovers the real answer instead of a guess.
    #[test]
    fn a_terminal_state_replays_the_stored_result() {
        use crate::exec_lifecycle::ExecState;
        let reply = state_reply(ExecState::Terminal, Some(ok_outcome_json()));
        match EdgeExecDisposition::from_reconciled_state(&reply) {
            EdgeExecDisposition::Executed { outcome } => {
                assert!(matches!(outcome, AgentOutcome::Ok(_)));
            }
            other => panic!("expected the stored result replayed, got {other:?}"),
        }
    }

    /// A terminal state whose result has aged out is honestly uncertain, not a
    /// fabricated success.
    #[test]
    fn a_terminal_state_without_a_result_is_unknown_not_invented() {
        use crate::exec_lifecycle::ExecState;
        let reply = state_reply(ExecState::Terminal, None);
        assert!(matches!(
            EdgeExecDisposition::from_reconciled_state(&reply),
            EdgeExecDisposition::ExecutionStateUnknown { .. }
        ));
    }

    /// Only a recorded spawn failure proves that native execution never started.
    #[test]
    fn only_failed_spawn_proves_not_executed() {
        use crate::exec_lifecycle::ExecState;
        assert!(
            EdgeExecDisposition::from_reconciled_state(&state_reply(ExecState::SpawnFailed, None))
                .proves_not_executed()
        );
        let unknown =
            EdgeExecDisposition::from_reconciled_state(&state_reply(ExecState::Unknown, None));
        assert!(matches!(
            unknown,
            EdgeExecDisposition::ExecutionStateUnknown { .. }
        ));
        assert!(!unknown.proves_not_executed());
    }

    /// The one genuinely-uncertain case: the host crashed and cannot say. This is
    /// what `ExecutionStateUnknown` is narrowed down to.
    #[test]
    fn only_a_lost_host_stays_unknown() {
        use crate::exec_lifecycle::ExecState;
        let reply = state_reply(ExecState::Indeterminate, None);
        let disposition = EdgeExecDisposition::from_reconciled_state(&reply);
        assert!(matches!(
            disposition,
            EdgeExecDisposition::ExecutionStateUnknown { .. }
        ));
        assert!(!disposition.proves_not_executed());
    }

    /// A still-running command has no settled answer to adopt, so the upstream
    /// stays uncertain rather than inventing one.
    #[test]
    fn a_still_running_command_has_no_settled_answer() {
        use crate::exec_lifecycle::ExecState;
        for state in [ExecState::Reserved, ExecState::Running] {
            assert!(matches!(
                EdgeExecDisposition::from_reconciled_state(&state_reply(state, None)),
                EdgeExecDisposition::ExecutionStateUnknown { .. }
            ));
        }
    }

    #[test]
    fn executed_and_unknown_do_not_prove_not_executed() {
        assert!(!executed_ok().proves_not_executed());
        assert!(
            !EdgeExecDisposition::ExecutionStateUnknown {
                reason: "connection lost".into(),
            }
            .proves_not_executed()
        );
    }

    #[test]
    fn payload_json_round_trips_each_variant() {
        let variants = vec![
            EdgeExecDisposition::RejectedBeforeDispatch {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::PermissionDenied,
                    "pep_rejected:authz",
                    false,
                ),
            },
            EdgeExecDisposition::DispatchFailedBeforeWorker {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::SessionUnavailable,
                    "worker unavailable",
                    true,
                ),
            },
            EdgeExecDisposition::HostAtCapacity {
                error: EdgeExecDisposition::safe_error(
                    AgentErrorKind::HostAtCapacity,
                    "host busy",
                    true,
                ),
            },
            executed_ok(),
            EdgeExecDisposition::Executed {
                outcome: AgentOutcome::Err(AgentError {
                    kind: AgentErrorKind::Timeout,
                    message: "timed out".into(),
                    retryable: false,
                    safe_for_model: true,
                    error_code: None,
                }),
            },
            EdgeExecDisposition::ExecutionStateUnknown {
                reason: "lost worker".into(),
            },
        ];
        for disposition in variants {
            let payload = EdgeExecResultPayload {
                request_id: "attempt_1".into(),
                disposition,
            };
            let json = serde_json::to_string(&payload).expect("json encode");
            let back: EdgeExecResultPayload = serde_json::from_str(&json).expect("json decode");
            assert_eq!(payload, back);
        }
    }

    #[test]
    fn disposition_tag_is_snake_case() {
        let json = serde_json::to_string(&EdgeExecDisposition::RejectedBeforeDispatch {
            error: EdgeExecDisposition::safe_error(AgentErrorKind::PermissionDenied, "x", false),
        })
        .unwrap();
        assert!(
            json.contains("\"kind\":\"rejected_before_dispatch\""),
            "{json}"
        );
    }

    fn sample_plan() -> ExecPlan {
        use crate::RiskLevel;
        use crate::exec::{
            ApprovalId, ExecExecutionBasis, ExecPlanDraft, ExecRequestId, ExecShellKind,
        };
        ExecPlan::from_draft(
            ExecRequestId("req-1".into()),
            "gen-1",
            ApprovalId("appr-1".into()),
            ExecPlanDraft {
                program: "powershell".into(),
                argv: vec!["-Command".into(), "Get-Service".into()],
                cwd: None,
                shell: ExecShellKind::Powershell,
                risk: RiskLevel::Low,
                io_mode: crate::exec::ExecIoMode::NonInteractive,
                execution_basis: ExecExecutionBasis::Template,
                template_id: "get_service".into(),
                fingerprint: "fp-1".into(),
                timeout_ms: 10_000,
                max_stdout_bytes: 65_536,
                max_stderr_bytes: 65_536,
                containment: crate::exec::ExecContainmentSnapshot::default(),
                snapshot_roots: vec![],
                sandbox_mode: crate::exec::ExecSandboxMode::Unrestricted,
                run_mode: crate::exec::ExecRunMode::Foreground,
            },
        )
    }

    fn sample_input() -> ExecInput {
        use crate::ExecTarget;
        ExecInput {
            target: ExecTarget::Shell {
                shell: "powershell".into(),
            },
            command: "Get-Service".into(),
            cwd: None,
            io_mode: crate::exec::ExecIoMode::NonInteractive,
            timeout_ms: 10_000,
            max_stdout_bytes: 65_536,
            max_stderr_bytes: 65_536,
            snapshot_roots: vec![],
            sandbox_mode: crate::exec::ExecSandboxMode::Unrestricted,
            run_mode: crate::exec::ExecRunMode::Foreground,
        }
    }

    #[test]
    fn request_payload_round_trips_and_rejects_unknown_sources() {
        let agentic = EdgeExecRequestPayload::Agentic {
            plan: sample_plan(),
            validation_input: sample_input(),
            session_connection_id: Some("controller-1".into()),
            carrier_id: None,
            secrets: Default::default(),
        };
        let json = serde_json::to_string(&agentic).expect("encode");
        let back: EdgeExecRequestPayload = serde_json::from_str(&json).expect("decode");
        assert_eq!(agentic, back);
        assert_eq!(back.plan(), &sample_plan());
        assert_eq!(back.into_plan(), sample_plan());
        assert!(
            serde_json::to_string(&agentic)
                .unwrap()
                .contains("\"source\":\"agentic\"")
        );
        // A removed source tag no longer decodes, so a bare plan cannot slip
        // past the daemon's `validation_input` re-classification.
        let mut removed: serde_json::Value = serde_json::from_str(&json).expect("value");
        removed["source"] = serde_json::Value::from("fleet");
        removed.as_object_mut().unwrap().remove("validation_input");
        assert!(serde_json::from_value::<EdgeExecRequestPayload>(removed).is_err());
        // No secrets: the field is absent on the wire.
        assert!(!json.contains("secrets"));
    }

    #[test]
    fn released_secrets_travel_as_a_plain_map_and_never_print() {
        let secrets = SecretValues(
            [("abcdefghijklmnop".to_owned(), "sk-private-value".to_owned())]
                .into_iter()
                .collect(),
        );
        let agentic = EdgeExecRequestPayload::Agentic {
            plan: sample_plan(),
            validation_input: sample_input(),
            session_connection_id: None,
            carrier_id: None,
            secrets: secrets.clone(),
        };
        let value = serde_json::to_value(&agentic).unwrap();
        assert_eq!(
            value["secrets"],
            serde_json::json!({"abcdefghijklmnop": "sk-private-value"})
        );
        let back: EdgeExecRequestPayload = serde_json::from_value(value).unwrap();
        assert_eq!(back.secrets(), &secrets);
        let printed = format!("{agentic:?}");
        assert!(printed.contains("abcdefghijklmnop"));
        assert!(!printed.contains("sk-private-value"));
        let wire = wincode::serialize(&secrets).unwrap();
        assert_eq!(
            wincode::deserialize::<SecretValues>(&wire).unwrap(),
            secrets
        );
    }

    /// A command lost with its worker settles exactly like an unavailable
    /// result, differing only in the model-facing explanation.
    #[test]
    fn a_command_lost_with_its_worker_settles_as_an_unknown_outcome() {
        let EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(lost)),
        } = EdgeExecDisposition::outcome_lost_with_worker()
        else {
            panic!("a lost command must settle as an executed result");
        };
        assert!(lost.started);
        assert_eq!(lost.exit_code, None);
        let failure = lost
            .failure
            .as_ref()
            .expect("an unknown outcome is a failure");
        assert_eq!(failure.kind, AgentErrorKind::TransportError);
        assert!(!failure.retryable);
        assert!(failure.safe_for_model);
        assert_eq!(
            failure.message,
            EdgeExecDisposition::OUTCOME_LOST_WITH_WORKER_MESSAGE
        );
        assert!(!EdgeExecDisposition::outcome_lost_with_worker().proves_not_executed());

        let EdgeExecDisposition::Executed {
            outcome: AgentOutcome::Ok(OperationOutput::Exec(mut unavailable)),
        } = EdgeExecDisposition::outcome_unavailable()
        else {
            panic!("an unavailable result must settle as an executed result");
        };
        unavailable.failure.as_mut().unwrap().message =
            EdgeExecDisposition::OUTCOME_LOST_WITH_WORKER_MESSAGE.into();
        assert_eq!(lost, unavailable);
    }

    /// A frame without the `source` tag is rejected — there is no bare-`ExecPlan`
    /// legacy form the daemon would silently accept.
    #[test]
    fn missing_source_tag_is_rejected() {
        let plan_json = serde_json::to_value(sample_plan()).unwrap();
        assert!(serde_json::from_value::<EdgeExecRequestPayload>(plan_json).is_err());
    }

    /// An `Agentic` frame missing its `validation_input` is rejected: the daemon
    /// cannot re-classify without it, so there is no fallback that would let a
    /// plan through unvalidated.
    #[test]
    fn agentic_without_validation_input_is_rejected() {
        let json = serde_json::json!({
            "source": "agentic",
            "plan": serde_json::to_value(sample_plan()).unwrap(),
        });
        assert!(serde_json::from_value::<EdgeExecRequestPayload>(json).is_err());
    }
}
