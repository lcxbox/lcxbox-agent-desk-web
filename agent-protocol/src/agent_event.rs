//! Neutral streaming event contract for AI Agent agent turns.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use wincode::{SchemaRead, SchemaWrite};

use crate::AgentError;
use crate::content_safety::StreamRetractionReason;
use crate::document_conversion::DocumentPreviewFrame;
use crate::provenance::AiProvenance;
use crate::visual_evidence::VisualEvidenceFrame;

/// Dispatch authority only. This grants no permission to retry the action.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ToolAuthority {
    PolicyAuto,
    CommandTemplate,
    OwnerNoReview,
    AiApproval,
    OwnerApproval,
    ScheduledRun,
    DirectoryScope,
}

/// The review of an individual action is separate from the grant it consumed.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
pub struct ToolAuthorization {
    pub authority: ToolAuthority,
    pub concrete_call_reviewed: bool,
}

/// Host-authored facts about a call. Device output cannot set this field.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Waiting,
    NotLoaded,
    Unavailable,
    InvalidInput,
    Skipped,
    Superseded,
    Denied,
    NotExecuted,
    Running,
    PreflightRejected,
    Unverified,
    CreatedWithoutAccess,
    Partial,
    Unknown,
    Completed,
    Failed,
}

/// Kind of a streamed [`AgentEvent`] frame. `Answer`, `Error`, and `Retracted` are terminal.
/// Lifecycle stage of `tool_model_output` for out-of-order merge protection.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelOutputStage {
    Preview,
    Final,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    SchemaWrite,
    SchemaRead,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventKind {
    /// A lifecycle status update (collecting / redacting / modeling / ...).
    Status,
    /// An incremental summary / answer token from the streaming model.
    Partial,
    /// Marks all provisional text since the previous commit as reviewed.
    /// Carries no text and is not terminal.
    PartialCommitted,
    /// Terminal: provisional text is atomically removed and replaced by a fixed,
    /// locally selected policy/unavailable/incomplete message.
    Retracted,
    /// Terminal: the agent turn failed.
    Error,
    /// An agentic turn has started (carries `turn_id`).
    TurnStarted,
    /// A tool call was dispatched (read tool) or is awaiting approval (mutating
    /// tool); carries `tool_name` + `tool_call_id` + `tool_arguments_json` (and
    /// `awaiting_approval`).
    ToolStarted,
    /// A dispatched tool call produced its result; carries `tool_call_id` +
    /// `tool_ok` + `tool_output`, plus `background_task_id` when execution
    /// continues in the background.
    ToolFinished,
    /// First outbound model-projected text committed for an existing tool result
    /// message (`message_id` + `tool_call_id` + `tool_model_output`).
    ToolModelOutputProjected,
    /// A screen frame was shown to the model and is available to the active
    /// owner stream as a bounded preview plus auditable metadata.
    VisualEvidence,
    /// A live owner-UI-only Typst document preview.
    DocumentPreview,
    /// Terminal for the current planning turn: a normalized permission batch was
    /// durably recorded and is waiting for a separate trusted user decision.
    PermissionRequired,
    /// Terminal: the agentic turn committed a final natural-language answer.
    Answer,
    /// Incremental readable model reasoning for the current step.
    /// Reuses `partial_summary` and is non-terminal.
    ReasoningPartial,
    /// Discards uncommitted reasoning/prose draft for the current model step
    /// before a retry without terminating the request stream.
    PartialDiscarded,
    /// Retracts a previously persisted assistant message after safety review.
    /// Carries only `turn_id` and `message_id` and is non-terminal.
    MessageRetracted,
}

/// One streamed frame of a AI Agent turn (server → control end).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, SchemaWrite, SchemaRead, ToSchema)]
pub struct AgentEvent {
    /// Correlates back to the originating AI Agent request.
    pub request_id: String,
    /// Monotonic per-stream sequence number.
    pub seq: u32,
    pub kind: AgentEventKind,
    /// `kind = Status`: the lifecycle phase name.
    #[serde(default)]
    pub status: Option<String>,
    /// Stable id of the durable receipt for a queued agent input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_request_id: Option<String>,
    /// Conversation that owns the queued receipt, including before its first turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_request_session_id: Option<String>,
    /// Whether the queued input waits behind other work at admission time.
    /// Display hint only; absent when the admission replayed an earlier row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_request_waiting: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_revision: Option<u64>,
    /// `kind = Partial`: an incremental summary fragment.
    #[serde(default)]
    pub partial_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_delta: Option<Box<crate::display::DisplayDelta>>,
    /// `kind = Error`: the failure (uses `AgentError` so `safe_for_model` /
    /// `retryable` carry through to the UI).
    #[serde(default)]
    pub error: Option<AgentError>,
    /// `kind = Retracted`, or a policy `Error` before/after provisional text:
    /// closed reason used to select the client-side safety guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retraction_reason: Option<StreamRetractionReason>,
    /// `kind = TurnStarted`: the id of the agentic turn that started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// `kind = Status`, `status = context_compacted`: committed checkpoint
    /// generation. Older control ends safely ignore this optional metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_generation: Option<u32>,
    /// `kind = Status`, `status = context_compacted`: number of original
    /// messages covered by the committed checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_message_count: Option<u32>,
    /// `kind = ToolStarted`: the model-facing name of the tool being run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// `kind = ToolStarted`: the raw JSON arguments produced by the model.
    /// Consumers may pretty-print valid JSON but must treat it as untrusted text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_arguments_json: Option<String>,
    /// `kind = ToolStarted` / `ToolFinished` / `ToolModelOutputProjected`:
    /// the tool call id, correlating the start and finish of one call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Result message id correlating `ToolFinished` and `ToolModelOutputProjected`
    /// with the authoritative persisted tool result message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// `kind = ToolStarted`: whether the tool is a mutating one waiting for the
    /// operator's approval (vs a read tool that runs immediately).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_approval: bool,
    /// `kind = ToolFinished`: whether the call produced a usable result (vs an
    /// error / rejection / unknown outcome).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_status: Option<ToolStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<ToolAuthorization>,
    /// `kind = ToolFinished`: the raw, bounded text returned by the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<String>,
    /// `kind = ToolFinished | ToolModelOutputProjected`: the protocol-neutral
    /// model-facing text projected for `message_id` when it differs from `tool_output`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_model_output: Option<String>,
    /// `kind = ToolFinished | ToolModelOutputProjected`: whether the model-facing
    /// output is an immediate redacted preview or frozen at first real Agent egress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_model_output_stage: Option<ModelOutputStage>,
    /// `kind = ToolFinished`: the server-issued execution request id when this
    /// result reports a command continuing as a background task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_task_id: Option<String>,
    /// `kind = ToolFinished`: optional screen evidence bound to this exact call.
    /// Pixel bytes exist only on the live owner stream; durable recovery uses
    /// the metadata-only session projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_evidence: Option<VisualEvidenceFrame>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_preview: Option<DocumentPreviewFrame>,
    /// Public selector of the device that produced an account-scoped preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_preview_target_ref: Option<String>,
    /// `kind = PermissionRequired`: stable id of the durable request projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_request_id: Option<String>,
    /// `kind = PermissionRequired`: bounded number of independently decidable
    /// items. Full request details come from the durable session projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_item_count: Option<u32>,
    /// `kind = Answer`: the agentic turn's final natural-language answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_annotations: Option<crate::desktop_assistance::DesktopAnnotations>,
    /// Machine-readable AI marking for answer content frames.
    /// Absent on non-content frames (status / tool / error). Its absence on a
    /// content frame does not mean "not AI" — the frame kind already establishes
    /// that; consumers mark such frames AI regardless (fail-closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<AiProvenance>,
    /// Monotonic identifier of the model attempt step within one request.
    /// Distinguishes drafts across retries and multi-step tool loops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_step_id: Option<u32>,
}

impl AgentEvent {
    /// An empty frame of `kind` with all payload fields cleared; the public
    /// constructors set only the field their kind carries.
    fn base(request_id: impl Into<String>, seq: u32, kind: AgentEventKind) -> Self {
        Self {
            request_id: request_id.into(),
            seq,
            kind,
            status: None,
            main_request_id: None,
            main_request_session_id: None,
            main_request_waiting: None,
            client_message_id: None,
            input_revision: None,
            partial_summary: None,
            display_delta: None,
            error: None,
            retraction_reason: None,
            turn_id: None,
            checkpoint_generation: None,
            covered_message_count: None,
            tool_name: None,
            tool_arguments_json: None,
            tool_call_id: None,
            message_id: None,
            awaiting_approval: false,
            tool_ok: None,
            tool_status: None,
            authorization: None,
            tool_output: None,
            tool_model_output: None,
            tool_model_output_stage: None,
            background_task_id: None,
            visual_evidence: None,
            document_preview: None,
            document_preview_target_ref: None,
            permission_request_id: None,
            permission_item_count: None,
            answer: None,
            desktop_annotations: None,
            provenance: None,
            model_step_id: None,
        }
    }

    /// Attach the request-local model step identifier to a draft/step frame.
    pub fn with_model_step_id(mut self, model_step_id: u32) -> Self {
        self.model_step_id = Some(model_step_id);
        self
    }

    /// Attach machine-readable AI provenance to an answer content frame. Emitters
    /// call this on the content frames they build; frames
    /// without it are still treated as AI by their kind (fail-closed).
    pub fn with_provenance(mut self, provenance: AiProvenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    /// A `Status` frame announcing a lifecycle phase.
    pub fn status(request_id: impl Into<String>, seq: u32, phase: impl Into<String>) -> Self {
        Self {
            status: Some(phase.into()),
            ..Self::base(request_id, seq, AgentEventKind::Status)
        }
    }

    pub fn queued(
        request_id: impl Into<String>,
        seq: u32,
        main_request_id: &str,
        session_id: &str,
        waiting: Option<bool>,
    ) -> Self {
        Self {
            main_request_id: Some(main_request_id.into()),
            main_request_session_id: Some(session_id.into()),
            main_request_waiting: waiting,
            ..Self::status(request_id, seq, "queued")
        }
    }

    pub fn with_admission(mut self, client_message_id: String, adjustment: Option<u64>) -> Self {
        self.client_message_id = Some(client_message_id);
        if let Some(revision) = adjustment {
            self.status = Some("accepted".into());
            self.input_revision = Some(revision);
            self.main_request_waiting = Some(false);
        }
        self
    }

    /// A lifecycle status associated with one agent turn.
    pub fn status_for_turn(
        request_id: impl Into<String>,
        seq: u32,
        phase: impl Into<String>,
        turn_id: impl Into<String>,
    ) -> Self {
        let mut event = Self::status(request_id, seq, phase);
        event.turn_id = Some(turn_id.into());
        event
    }

    /// A context-compaction status carrying only non-sensitive checkpoint
    /// metadata; the summary and provider details never enter the stream.
    pub fn context_compacted(
        request_id: impl Into<String>,
        seq: u32,
        turn_id: impl Into<String>,
        generation: u32,
        covered_message_count: u32,
    ) -> Self {
        let mut event = Self::status_for_turn(request_id, seq, "context_compacted", turn_id);
        event.checkpoint_generation = Some(generation);
        event.covered_message_count = Some(covered_message_count);
        event
    }

    /// A `Partial` frame carrying a streaming summary / answer fragment.
    pub fn partial(request_id: impl Into<String>, seq: u32, fragment: impl Into<String>) -> Self {
        Self {
            partial_summary: Some(fragment.into()),
            ..Self::base(request_id, seq, AgentEventKind::Partial)
        }
    }
    /// A non-terminal marker committing all provisional text emitted since the
    /// previous commit marker.
    pub fn partial_committed(request_id: impl Into<String>, seq: u32) -> Self {
        Self::base(request_id, seq, AgentEventKind::PartialCommitted)
    }

    /// A terminal retraction. It never carries the provisional text, provider
    /// rationale, category, or threshold.
    pub fn retracted(
        request_id: impl Into<String>,
        seq: u32,
        reason: StreamRetractionReason,
        error: Option<AgentError>,
    ) -> Self {
        Self {
            retraction_reason: Some(reason),
            error,
            ..Self::base(request_id, seq, AgentEventKind::Retracted)
        }
    }

    /// A terminal `Error` frame.
    pub fn error(request_id: impl Into<String>, seq: u32, error: AgentError) -> Self {
        Self {
            error: Some(error),
            ..Self::base(request_id, seq, AgentEventKind::Error)
        }
    }

    /// A terminal policy `Error` when no provisional text needs retracting. The
    /// reason remains machine-readable so `SafeRedirect` is not collapsed into a
    /// generic blocked message.
    pub fn error_with_retraction_reason(
        request_id: impl Into<String>,
        seq: u32,
        error: AgentError,
        reason: StreamRetractionReason,
    ) -> Self {
        Self {
            error: Some(error),
            retraction_reason: Some(reason),
            ..Self::base(request_id, seq, AgentEventKind::Error)
        }
    }

    /// A `TurnStarted` frame announcing an agentic turn.
    pub fn turn_started(
        request_id: impl Into<String>,
        seq: u32,
        turn_id: impl Into<String>,
    ) -> Self {
        Self {
            turn_id: Some(turn_id.into()),
            ..Self::base(request_id, seq, AgentEventKind::TurnStarted)
        }
    }

    /// A `ToolStarted` frame: a read tool dispatched, or — when
    /// `awaiting_approval` — a mutating tool waiting for the operator.
    pub fn tool_started(
        request_id: impl Into<String>,
        seq: u32,
        tool_name: impl Into<String>,
        tool_call_id: impl Into<String>,
        awaiting_approval: bool,
        arguments_json: impl Into<String>,
    ) -> Self {
        Self {
            tool_name: Some(tool_name.into()),
            tool_call_id: Some(tool_call_id.into()),
            awaiting_approval,
            tool_arguments_json: Some(arguments_json.into()),
            ..Self::base(request_id, seq, AgentEventKind::ToolStarted)
        }
    }

    /// A `ToolFinished` frame: a dispatched tool call produced its result.
    pub fn tool_finished(
        request_id: impl Into<String>,
        seq: u32,
        tool_call_id: impl Into<String>,
        ok: bool,
        output: impl Into<String>,
    ) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            tool_ok: Some(ok),
            tool_output: Some(output.into()),
            ..Self::base(request_id, seq, AgentEventKind::ToolFinished)
        }
    }

    /// Attach the durable result message id to a `ToolFinished` frame.
    pub fn with_message_id(mut self, message_id: impl Into<String>) -> Self {
        self.message_id = Some(message_id.into());
        self
    }

    /// Attach an immediate, fully redacted model-facing preview to a `ToolFinished` frame.
    pub fn with_tool_model_output_preview(mut self, model_output: Option<String>) -> Self {
        self.tool_model_output = model_output;
        self.tool_model_output_stage = Some(ModelOutputStage::Preview);
        self
    }

    /// A `ToolModelOutputProjected` frame freezing or correcting the model-facing
    /// output of an already-finished tool result message identified by `message_id`.
    /// Passing `None` signals that the final model-facing output reverted to raw text.
    pub fn tool_model_output_projected(
        request_id: impl Into<String>,
        seq: u32,
        message_id: impl Into<String>,
        tool_call_id: impl Into<String>,
        model_output: Option<String>,
    ) -> Self {
        Self {
            message_id: Some(message_id.into()),
            tool_call_id: Some(tool_call_id.into()),
            tool_model_output: model_output,
            tool_model_output_stage: Some(ModelOutputStage::Final),
            ..Self::base(request_id, seq, AgentEventKind::ToolModelOutputProjected)
        }
    }

    /// Attach the stable background-task correlation id to a `ToolFinished`
    /// dispatch receipt.
    pub fn with_background_task_id(mut self, background_task_id: impl Into<String>) -> Self {
        self.background_task_id = Some(background_task_id.into());
        self
    }

    pub fn visual_evidence(
        request_id: impl Into<String>,
        seq: u32,
        visual_evidence: VisualEvidenceFrame,
    ) -> Self {
        Self {
            visual_evidence: Some(visual_evidence),
            ..Self::base(request_id, seq, AgentEventKind::VisualEvidence)
        }
    }

    pub fn document_preview(
        request_id: impl Into<String>,
        seq: u32,
        document_preview: DocumentPreviewFrame,
        target_ref: Option<String>,
    ) -> Self {
        Self {
            document_preview: Some(document_preview),
            document_preview_target_ref: target_ref,
            ..Self::base(request_id, seq, AgentEventKind::DocumentPreview)
        }
    }

    pub fn permission_required(
        request_id: impl Into<String>,
        seq: u32,
        permission_request_id: impl Into<String>,
        item_count: u32,
    ) -> Self {
        Self {
            permission_request_id: Some(permission_request_id.into()),
            permission_item_count: Some(item_count),
            ..Self::base(request_id, seq, AgentEventKind::PermissionRequired)
        }
    }

    /// A terminal `Answer` frame carrying the agentic turn's final answer text.
    pub fn answer(request_id: impl Into<String>, seq: u32, answer: impl Into<String>) -> Self {
        Self {
            answer: Some(answer.into()),
            ..Self::base(request_id, seq, AgentEventKind::Answer)
        }
    }

    /// A non-terminal `ReasoningPartial` frame carrying incremental readable reasoning.
    pub fn reasoning_partial(
        request_id: impl Into<String>,
        seq: u32,
        delta: impl Into<String>,
    ) -> Self {
        Self {
            partial_summary: Some(delta.into()),
            ..Self::base(request_id, seq, AgentEventKind::ReasoningPartial)
        }
    }

    /// A non-terminal `PartialDiscarded` frame clearing the current step's draft before a retry.
    pub fn partial_discarded(request_id: impl Into<String>, seq: u32) -> Self {
        Self::base(request_id, seq, AgentEventKind::PartialDiscarded)
    }

    /// A non-terminal retraction removing a previously persisted assistant message.
    /// Carries only `turn_id` and `message_id`; never original text or rationale.
    pub fn message_retracted(
        request_id: String,
        seq: u32,
        turn_id: String,
        message_id: String,
    ) -> Self {
        Self {
            turn_id: Some(turn_id),
            message_id: Some(message_id),
            ..Self::base(request_id, seq, AgentEventKind::MessageRetracted)
        }
    }

    /// Whether this is a terminal frame. `PartialCommitted` is deliberately
    /// non-terminal; `Retracted` participates in the exactly-one terminal latch.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.kind,
            AgentEventKind::Answer
                | AgentEventKind::Error
                | AgentEventKind::Retracted
                | AgentEventKind::PermissionRequired
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_kinds_are_closed() {
        assert!(!AgentEvent::status("r", 0, "running").is_terminal());
        assert!(AgentEvent::answer("r", 1, "done").is_terminal());
        assert!(
            !AgentEvent::tool_model_output_projected(
                "r",
                2,
                "msg-1",
                "call-1",
                Some("proj".into())
            )
            .is_terminal()
        );
    }

    #[test]
    fn message_retracted_is_non_terminal_and_carries_only_ids() {
        let event =
            AgentEvent::message_retracted("req-1".into(), 7, "turn-1".into(), "msg-1".into());
        assert_eq!(event.kind, AgentEventKind::MessageRetracted);
        assert!(!event.is_terminal());
        assert_eq!(event.turn_id.as_deref(), Some("turn-1"));
        assert_eq!(event.message_id.as_deref(), Some("msg-1"));
        assert!(event.retraction_reason.is_none());
        assert!(event.answer.is_none());
        assert!(event.partial_summary.is_none());

        let json = serde_json::to_string(&event).unwrap();
        let decoded: AgentEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, event);
        let wire = wincode::serialize(&event).unwrap();
        let decoded_wire: AgentEvent = wincode::deserialize(&wire).unwrap();
        assert_eq!(decoded_wire, event);
    }

    #[test]
    fn tool_model_output_projected_roundtrips_json_and_wincode() {
        let finished = AgentEvent::tool_finished("req-1", 1, "call-1", true, "raw")
            .with_message_id("msg-1")
            .with_tool_model_output_preview(Some("preview-view".into()));
        let projected = AgentEvent::tool_model_output_projected(
            "req-1",
            2,
            "msg-1",
            "call-1",
            Some("model-view".into()),
        );
        let reverted = AgentEvent::tool_model_output_projected("req-1", 3, "msg-1", "call-1", None);
        for event in [&finished, &projected, &reverted] {
            let json = serde_json::to_string(event).unwrap();
            let decoded: AgentEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, event);
            let wire = wincode::serialize(event).unwrap();
            let decoded_wire: AgentEvent = wincode::deserialize(&wire).unwrap();
            assert_eq!(&decoded_wire, event);
        }
    }
}
