//! Streaming bridge: maps the agentic loop's [`TurnSink`] lifecycle onto
//! [`AgentEvent`] wire frames.
//!
//! Both runtimes drive the same loop and both surface progress to the control end
//! as notification-style `AgentEvent` frames, so the mapping lives here once —
//! the Direct runtime and the manager wrap it over their own outbound channels and
//! can never drift on frame shape, sequencing, or terminal semantics.
//!
//! A [`StreamingTurnSink`] owns a monotonic `seq` and a `terminated` latch: the
//! loop's `on_answer_committed` emits the terminal [`AgentEventKind::Answer`],
//! and the runtime maps any non-answered outcome to a terminal
//! [`AgentEventKind::Error`] via [`StreamingTurnSink::finish_outcome`]. The
//! latch guarantees exactly one terminal frame even if a late save error follows a
//! committed answer. The loop does not push the turn's start through `TurnSink`
//! (it has no turn id), so the runtime emits it via
//! [`StreamingTurnSink::turn_started`] before running the turn.

use desk_agent_protocol::agent_event::AgentEvent;
use desk_agent_protocol::content_safety::StreamRetractionReason;
use desk_agent_protocol::provenance::AiProvenance;
use desk_agent_protocol::{AgentError, AgentErrorKind};
use desk_utils::error::DeskErrorCode;

use crate::agent_loop::{CircuitBreakReason, LoopOutcome};
use crate::content_safety::{content_blocked_error, stream_retraction_reason_for};
use crate::seam::TurnSink;

/// Emits assembled [`AgentEvent`] frames over a runtime's outbound channel. The
/// Direct runtime implements it over the connection's frame sender; the manager
/// over its cross-instance stream. A blanket impl covers any `Fn(AgentEvent)`,
/// so a runtime can pass a closure that forwards to its existing sink.
pub trait AgentFrameSink {
    fn emit(&self, event: AgentEvent);
}

impl<F: Fn(AgentEvent)> AgentFrameSink for F {
    fn emit(&self, event: AgentEvent) {
        self(event)
    }
}

/// A [`TurnSink`] that turns the loop's streaming + lifecycle callbacks into
/// `AgentEvent` frames with a monotonic `seq`, forwarding each to a
/// [`AgentFrameSink`]. Holds a `terminated` latch so at most one terminal frame
/// (an `Answer` or an `Error`) is ever emitted for the request.
pub struct StreamingTurnSink<S> {
    sink: S,
    preview: Option<Box<crate::openui::Preview>>,
    request_id: String,
    seq: u32,
    terminated: bool,
    uncommitted_partial: bool,
    uncommitted_reasoning: bool,
    model_step_id: u32,
    emitted_reasoning: String,
    pending_reasoning_ws: String,
    reasoning_bytes: usize,
    reasoning_capped: bool,
    context_compacted_generation: Option<u32>,
    context_compressing_generation: Option<u32>,
    /// Machine-readable AI marking stamped onto the terminal `Answer` frame, when
    /// the upper layer (which knows the model and has a clock) injected one before
    /// running the turn. This crate has neither, so it carries the pre-built stamp
    /// rather than building it here.
    provenance: Option<AiProvenance>,
}

impl<S: AgentFrameSink> StreamingTurnSink<S> {
    /// Build a sink streaming a single diagnose request's frames to `sink`.
    pub fn new(sink: S, request_id: impl Into<String>) -> Self {
        Self::starting_at(sink, request_id, 0)
    }

    /// Build a sink whose first emitted frame uses `initial_seq`. Runtimes that
    /// emitted collection/modeling status frames before entering the shared loop
    /// use this to preserve one monotonic request stream.
    pub fn starting_at(sink: S, request_id: impl Into<String>, initial_seq: u32) -> Self {
        Self {
            sink,
            request_id: request_id.into(),
            preview: None,
            seq: initial_seq,
            terminated: false,
            uncommitted_partial: false,
            uncommitted_reasoning: false,
            model_step_id: 1,
            emitted_reasoning: String::new(),
            pending_reasoning_ws: String::new(),
            reasoning_bytes: 0,
            reasoning_capped: false,
            context_compacted_generation: None,
            context_compressing_generation: None,
            provenance: None,
        }
    }

    /// Inject the AI provenance to stamp onto the terminal `Answer` frame. The
    /// upper layer builds it (it knows the marking scheme and has a clock, which
    /// this crate lacks) and sets it before the turn runs; this crate only carries
    /// it through. The answer is marked AI by its frame kind regardless, so a sink
    /// with no injected provenance still emits a valid (unenriched) answer frame.
    pub fn set_provenance(&mut self, provenance: AiProvenance) {
        self.provenance = Some(provenance);
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.seq;
        self.seq += 1;
        s
    }

    /// Emit a `TurnStarted` frame. The loop does not push the turn start through
    /// `TurnSink`; the runtime (which owns the turn id) emits it before running the
    /// turn so the control end can show the turn beginning.
    pub fn turn_started(&mut self, turn_id: &str) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink
            .emit(AgentEvent::turn_started(&self.request_id, seq, turn_id));
    }

    /// Emit a terminal `Error` frame, unless a terminal frame was already sent
    /// (so a save error following a committed answer cannot double-terminate the
    /// stream).
    pub fn error(&mut self, error: AgentError) {
        self.emit_error(error, None);
    }

    fn has_uncommitted_stream(&self) -> bool {
        self.uncommitted_partial || self.uncommitted_reasoning
    }

    fn display_frames(&mut self, delta: &str, end: Option<&str>) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        let frames = preview.push(delta, end, crate::model_observability::tool::now_ms());
        for data in frames {
            let seq = self.next_seq();
            let preview = self.preview.as_ref().unwrap();
            let mut frame = AgentEvent::partial(&self.request_id, seq, "")
                .with_model_step_id(self.model_step_id);
            if preview.enabled() {
                frame.partial_summary = None;
                frame.message_id = Some(preview.id.clone());
                frame.turn_id = Some(preview.turn.clone());
                frame.display_delta = Some(Box::new(data));
            } else {
                frame.partial_summary = Some(crate::openui::Document::readable(&[data.part]));
            }
            self.uncommitted_partial = true;
            self.sink.emit(frame);
        }
    }

    fn reset_step_draft(&mut self) {
        self.preview = None;
        self.uncommitted_partial = false;
        self.uncommitted_reasoning = false;
        self.emitted_reasoning.clear();
        self.pending_reasoning_ws.clear();
        self.reasoning_bytes = 0;
        self.reasoning_capped = false;
    }

    fn emit_error(&mut self, error: AgentError, reason: Option<StreamRetractionReason>) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        let event = match reason {
            Some(reason) => {
                AgentEvent::error_with_retraction_reason(&self.request_id, seq, error, reason)
            }
            None => AgentEvent::error(&self.request_id, seq, error),
        };
        self.sink.emit(event);
        self.reset_step_draft();
        self.terminated = true;
    }

    /// Map a loop outcome to its terminal frame: a successful `Answered` already
    /// emitted its `Answer` via [`TurnSink::on_answer_committed`], so nothing more
    /// is sent. Committed platform waits close without model text;
    /// rejected outcomes receive a terminal error.
    pub fn finish_outcome(&mut self, outcome: &LoopOutcome) {
        if matches!(outcome, LoopOutcome::Superseded { .. }) && !self.terminated {
            let seq = self.next_seq();
            self.sink.emit(AgentEvent::retracted(
                &self.request_id,
                seq,
                StreamRetractionReason::Superseded,
                None,
            ));
            self.terminated = true;
            return;
        }
        if let LoopOutcome::RequestQueued {
            client_message_id,
            adjustment,
            request_id,
            session_id,
            waiting,
        } = outcome
        {
            if !self.terminated {
                let seq = self.next_seq();
                self.sink.emit(
                    AgentEvent::queued(&self.request_id, seq, request_id, session_id, *waiting)
                        .with_admission(client_message_id.clone(), *adjustment),
                );
                self.terminated = true;
            }
            return;
        }
        if let LoopOutcome::ContentRejected(decision) = outcome
            && let Some(reason) = stream_retraction_reason_for(*decision)
        {
            self.emit_error(content_blocked_error(), Some(reason));
            return;
        }

        if let Some(err) = terminal_error_for(outcome) {
            self.error(err);
        }
    }

    #[cfg(test)]
    /// Whether a terminal frame (answer or error) has been emitted.
    pub fn is_terminated(&self) -> bool {
        self.terminated
    }
}

impl<S: AgentFrameSink> TurnSink for StreamingTurnSink<S> {
    fn on_reasoning_delta(&mut self, delta: &str) {
        if self.terminated || self.reasoning_capped || delta.is_empty() {
            return;
        }
        let remaining = crate::reasoning_display::MAX_BYTES.saturating_sub(self.reasoning_bytes);
        let mut end = delta.len().min(remaining);
        while !delta.is_char_boundary(end) {
            end -= 1;
        }
        if end < delta.len() {
            self.reasoning_capped = true;
        }
        let slice = &delta[..end];
        if slice.is_empty() {
            return;
        }
        self.reasoning_bytes += slice.len();
        if !self.uncommitted_reasoning && slice.trim().is_empty() {
            self.pending_reasoning_ws.push_str(slice);
            return;
        }
        let emitted = if self.pending_reasoning_ws.is_empty() {
            slice.to_owned()
        } else {
            let mut combined = std::mem::take(&mut self.pending_reasoning_ws);
            combined.push_str(slice);
            combined
        };
        self.emitted_reasoning.push_str(&emitted);
        let seq = self.next_seq();
        self.sink.emit(
            AgentEvent::reasoning_partial(&self.request_id, seq, emitted)
                .with_model_step_id(self.model_step_id),
        );
        self.uncommitted_reasoning = true;
    }

    fn verify_reasoning_projection(&self, final_display_reasoning: Option<&str>) -> bool {
        if !self.uncommitted_reasoning {
            return true;
        }
        final_display_reasoning
            .is_some_and(|text| text.starts_with(self.emitted_reasoning.as_str()))
    }

    fn begin_display(&mut self, id: &str, turn: &str, sources: Option<&crate::openui::Sources>) {
        self.preview = Some(crate::openui::Preview::new(
            id.into(),
            turn,
            sources.cloned(),
        ))
    }
    fn finish_display(&mut self, text: &str) {
        if !self.terminated
            && self
                .preview
                .as_ref()
                .is_some_and(|p| p.enabled() || p.has_input())
        {
            self.display_frames("", Some(text))
        }
    }
    fn display_answer(&mut self, id: &str, turn: &str, text: &str) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        let mut frame = AgentEvent::answer(&self.request_id, seq, text).with_message_id(id);
        frame.turn_id = Some(turn.into());
        frame.provenance = self.provenance.clone();
        self.sink.emit(frame);
        self.reset_step_draft();
        self.terminated = true;
    }
    fn on_text_delta(&mut self, delta: &str) {
        // Provisional streaming text; the committed answer is authoritative. Skip
        // empty deltas to avoid emitting no-op partial frames.
        if self.terminated || delta.is_empty() {
            return;
        }
        if self.preview.is_some() {
            self.display_frames(delta, None);
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(
            AgentEvent::partial(&self.request_id, seq, delta)
                .with_model_step_id(self.model_step_id),
        );
        self.uncommitted_partial = true;
    }

    fn on_partial_committed(&mut self) {
        if self.terminated || !self.has_uncommitted_stream() {
            return;
        }
        let seq = self.next_seq();
        let mut frame = AgentEvent::partial_committed(&self.request_id, seq)
            .with_model_step_id(self.model_step_id);
        if let Some(p) = self.preview.as_ref().filter(|p| p.enabled()) {
            frame.message_id = Some(p.id.clone());
            frame.turn_id = Some(p.turn.clone());
        }
        self.sink.emit(frame);
        self.uncommitted_partial = false;
        self.uncommitted_reasoning = false;
    }

    fn on_model_step_committed(&mut self) {
        if self.terminated {
            return;
        }
        self.reset_step_draft();
        self.model_step_id = self.model_step_id.saturating_add(1);
    }

    fn on_turn_retracted(&mut self, reason: StreamRetractionReason, error: Option<AgentError>) {
        if self.terminated {
            return;
        }
        if self.has_uncommitted_stream() {
            let seq = self.next_seq();
            self.sink.emit(
                AgentEvent::retracted(&self.request_id, seq, reason, error)
                    .with_model_step_id(self.model_step_id),
            );
            self.reset_step_draft();
            self.terminated = true;
        } else if let Some(error) = error {
            self.emit_error(error, Some(reason));
        }
    }

    fn on_tool_started(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::tool_started(
            &self.request_id,
            seq,
            tool_name,
            call_id,
            false,
            arguments_json,
        ));
    }

    fn on_awaiting_approval(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::tool_started(
            &self.request_id,
            seq,
            tool_name,
            call_id,
            true,
            arguments_json,
        ));
    }

    fn on_tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
    ) {
        self.on_tool_outcome(call_id, ok, output, background_task_id, None, None);
    }
    fn on_tool_outcome(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        self.on_tool_outcome_for_message(
            None,
            call_id,
            ok,
            output,
            background_task_id,
            status,
            authorization,
        );
    }
    fn on_tool_outcome_for_message(
        &mut self,
        message_id: Option<&str>,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        let mut event = AgentEvent::tool_finished(&self.request_id, seq, call_id, ok, output);
        if let Some(message_id) = message_id {
            event = event.with_message_id(message_id);
        }
        if let Some(background_task_id) = background_task_id {
            event = event.with_background_task_id(background_task_id);
        }
        event.tool_status = status;
        event.authorization = authorization;
        self.sink.emit(event);
    }
    fn on_tool_outcome_with_preview(
        &mut self,
        message_id: Option<&str>,
        call_id: &str,
        ok: bool,
        output: &str,
        model_output_preview: Option<Option<&str>>,
        background_task_id: Option<&str>,
        status: Option<desk_agent_protocol::agent_event::ToolStatus>,
        authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        let mut event = AgentEvent::tool_finished(&self.request_id, seq, call_id, ok, output);
        if let Some(message_id) = message_id {
            event = event.with_message_id(message_id);
        }
        if let Some(preview) = model_output_preview {
            event = event.with_tool_model_output_preview(preview.map(str::to_owned));
        }
        if let Some(background_task_id) = background_task_id {
            event = event.with_background_task_id(background_task_id);
        }
        event.tool_status = status;
        event.authorization = authorization;
        self.sink.emit(event);
    }
    fn on_tool_model_output(
        &mut self,
        message_id: &str,
        call_id: &str,
        model_output: Option<&str>,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::tool_model_output_projected(
            &self.request_id,
            seq,
            message_id,
            call_id,
            model_output.map(str::to_owned),
        ));
    }

    fn on_visual_evidence(
        &mut self,
        evidence: &desk_agent_protocol::visual_evidence::VisualEvidenceFrame,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::visual_evidence(
            &self.request_id,
            seq,
            evidence.clone(),
        ));
    }

    fn on_document_preview(
        &mut self,
        preview: &desk_agent_protocol::document_conversion::DocumentPreviewFrame,
        target_ref: Option<&str>,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::document_preview(
            &self.request_id,
            seq,
            preview.clone(),
            target_ref.map(str::to_owned),
        ));
    }

    fn on_permission_requested(&mut self, request_id: &str, item_count: usize) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::permission_required(
            &self.request_id,
            seq,
            request_id,
            u32::try_from(item_count).unwrap_or(u32::MAX),
        ));
        self.reset_step_draft();
        self.terminated = true;
    }

    fn on_answer_committed(&mut self, text: &str) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        let mut frame = AgentEvent::answer(&self.request_id, seq, text);
        if let Some(provenance) = &self.provenance {
            frame = frame.with_provenance(provenance.clone());
        }
        self.sink.emit(frame);
        self.reset_step_draft();
        self.terminated = true;
    }

    fn on_context_adjusted(
        &mut self,
        turn_id: &str,
        kind: crate::model_context::ContextNoticeKind,
    ) {
        if self.terminated {
            return;
        }
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::status_for_turn(
            &self.request_id,
            seq,
            kind.status().replace('-', "_"),
            turn_id,
        ));
    }

    fn on_context_compressing(&mut self, turn_id: &str, generation: u32) {
        if self.terminated || self.context_compressing_generation == Some(generation) {
            return;
        }
        self.context_compressing_generation = Some(generation);
        let seq = self.next_seq();
        let mut event =
            AgentEvent::status_for_turn(&self.request_id, seq, "context_compressing", turn_id);
        event.checkpoint_generation = Some(generation);
        self.sink.emit(event);
    }

    fn on_context_compacted(&mut self, turn_id: &str, generation: u32, covered_message_count: u32) {
        if self.terminated || self.context_compacted_generation == Some(generation) {
            return;
        }
        self.context_compacted_generation = Some(generation);
        let seq = self.next_seq();
        self.sink.emit(AgentEvent::context_compacted(
            &self.request_id,
            seq,
            turn_id,
            generation,
            covered_message_count,
        ));
    }

    fn on_turn_discarded(&mut self) {
        if self.terminated {
            return;
        }
        if self.has_uncommitted_stream() {
            let seq = self.next_seq();
            self.sink.emit(
                AgentEvent::partial_discarded(&self.request_id, seq)
                    .with_model_step_id(self.model_step_id),
            );
        }
        self.reset_step_draft();
        self.model_step_id = self.model_step_id.saturating_add(1);
    }
}

/// The terminal [`AgentError`] for a non-answered loop outcome, or `None` for a
/// successful `Answered` turn (whose `Answer` frame already closed the stream).
/// Messages are deliberately generic (model-safe): they carry no internal turn
/// details that could be fed back to a model.
pub fn terminal_error_for(outcome: &LoopOutcome) -> Option<AgentError> {
    let err = match outcome {
        LoopOutcome::GoalYielded
        | LoopOutcome::Answered(_)
        | LoopOutcome::GoalControlled { .. }
        | LoopOutcome::Superseded { .. }
        | LoopOutcome::PermissionRequested { .. }
        | LoopOutcome::DecisionRequested { .. }
        | LoopOutcome::RequestQueued { .. }
        | LoopOutcome::GoalOpenRequested { .. }
        | LoopOutcome::SubAgentsWaiting { .. }
        | LoopOutcome::SubAgentYielded => return None,
        LoopOutcome::ContentRejected(_) => crate::content_safety::content_blocked_error(),
        LoopOutcome::ContentSafetyUnavailable(error) => error.clone(),
        LoopOutcome::Truncated => AgentError {
            kind: AgentErrorKind::OutputLimitExceeded,
            message: "the model reached its output token limit; increase the model output budget or request a shorter response".into(),
            retryable: true,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_AGENT_RESPONSE_TRUNCATED.code()),
        },
        LoopOutcome::ContextWindowExceeded => AgentError {
            kind: AgentErrorKind::InvalidInput,
            message: "the model context window was exceeded; shorten the conversation or evidence"
                .into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code()),
        },
        LoopOutcome::CircuitBreak(reason) => {
            let (message, error_code) = match reason {
                CircuitBreakReason::StepBudget => (
                    "the agent stopped after too many steps without reaching an answer",
                    DeskErrorCode::AI_AGENT_STEP_LIMIT_EXCEEDED,
                ),
                CircuitBreakReason::SameToolRepeat => (
                    "the agent stopped after repeating the same action too many times",
                    DeskErrorCode::AGENT_SAME_TOOL_REPEAT_LIMIT,
                ),
            };
            AgentError {
                kind: AgentErrorKind::Internal,
                message: message.into(),
                retryable: false,
                safe_for_model: true,
                error_code: Some(error_code.code()),
            }
        }
        LoopOutcome::ProtocolError(_) => AgentError {
            kind: AgentErrorKind::Internal,
            message: "the model returned an invalid response".into(),
            retryable: true,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_AGENT_PROTOCOL_VIOLATION.code()),
        },
        LoopOutcome::TurnBusy => AgentError {
            kind: AgentErrorKind::SessionUnavailable,
            message: "a diagnosis is already running for this conversation".into(),
            retryable: true,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_AGENT_TURN_BUSY.code()),
        },
        LoopOutcome::SubjectRejected(_) => AgentError {
            kind: AgentErrorKind::PermissionDenied,
            message: "this conversation belongs to a different user".into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(DeskErrorCode::AI_AGENT_SUBJECT_MISMATCH.code()),
        },
    };
    Some(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ModelTurnError, StopReason};
    use crate::session::SubjectMismatch;
    use desk_agent_protocol::agent_event::AgentEventKind;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A recording frame sink: a closure pushing each frame into a shared buffer.
    fn recorder() -> (Rc<RefCell<Vec<AgentEvent>>>, impl Fn(AgentEvent)) {
        let store = Rc::new(RefCell::new(Vec::new()));
        let s = store.clone();
        (store, move |e| s.borrow_mut().push(e))
    }

    #[test]
    fn chart_frames_round_trip_and_discard_without_exposing_source() {
        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "request");
        bridge.begin_display("answer", "turn", Some(&Default::default()));
        bridge.on_text_delta("```openui\n");
        bridge.on_text_delta(
            r#"root = Stack([GeneratedChart("line","Cost","USD",["Plan"],[["Jan",120]"#,
        );
        bridge.on_turn_discarded();
        bridge.on_text_delta("Retry");
        let frames = store.borrow();
        let encoded = serde_json::to_string(&frames[0]).unwrap();
        assert!(!encoded.contains("GeneratedChart"));
        let decoded: AgentEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, frames[0]);
        assert!(decoded.partial_summary.is_none());
        assert_eq!(decoded.turn_id.as_deref(), Some("turn"));
        assert_eq!(decoded.message_id.as_deref(), Some("answer"));
        assert_eq!(decoded.model_step_id, Some(1));
        let delta = decoded.display_delta.unwrap();
        assert!(delta.is_start);
        assert_eq!(delta.part.rows[0].values, [Some("120".into())]);
        assert_eq!(frames[1].kind, AgentEventKind::PartialDiscarded);
        assert_eq!(frames[2].model_step_id, Some(2));
        assert_eq!(frames[2].partial_summary.as_deref(), Some("Retry"));
        assert!(frames[2].display_delta.is_none());
        assert_eq!(frames[2].seq, 2);
    }

    /// A read-tool turn maps to TurnStarted → ToolStarted → ToolFinished → Answer
    /// with a gapless monotonic seq and the right payload on each frame.
    #[test]
    fn maps_turn_tool_and_answer_frames_in_order() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "req-1");
        b.turn_started("turn-1");
        b.on_tool_started("sysinfo", "c1", r#"{"limit":5}"#);
        b.on_tool_finished("c1", true, "five processes", None);
        b.on_answer_committed("all good");

        let ev = store.borrow();
        let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                AgentEventKind::TurnStarted,
                AgentEventKind::ToolStarted,
                AgentEventKind::ToolFinished,
                AgentEventKind::Answer,
            ]
        );
        assert_eq!(
            ev.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(ev.iter().all(|e| e.request_id == "req-1"));
        assert_eq!(ev[0].turn_id.as_deref(), Some("turn-1"));
        assert_eq!(ev[1].tool_name.as_deref(), Some("sysinfo"));
        assert_eq!(ev[1].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(ev[1].tool_arguments_json.as_deref(), Some(r#"{"limit":5}"#));
        assert!(!ev[1].awaiting_approval);
        assert_eq!(ev[2].tool_ok, Some(true));
        assert_eq!(ev[2].tool_output.as_deref(), Some("five processes"));
        assert!(ev[2].background_task_id.is_none());
        assert_eq!(ev[3].answer.as_deref(), Some("all good"));
        assert!(ev[3].is_terminal());
        assert!(b.is_terminated());
    }

    #[test]
    fn queued_frame_carries_the_admission_waiting_hint() {
        for waiting in [Some(true), Some(false), None] {
            let (store, sink) = recorder();
            let mut bridge = StreamingTurnSink::new(sink, "req-1");
            bridge.finish_outcome(&LoopOutcome::RequestQueued {
                client_message_id: "user".into(),
                adjustment: None,
                request_id: "main-1".into(),
                session_id: "session-1".into(),
                waiting,
            });
            let events = store.borrow();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].status.as_deref(), Some("queued"));
            assert_eq!(events[0].main_request_id.as_deref(), Some("main-1"));
            assert_eq!(events[0].main_request_waiting, waiting);
            let json = serde_json::to_value(&events[0]).unwrap();
            assert_eq!(
                json.get("main_request_waiting").is_some(),
                waiting.is_some(),
                "an unknown hint is omitted from the frame"
            );
        }
    }

    #[test]
    fn background_dispatch_frame_carries_structured_task_id() {
        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "req-1");
        bridge.on_tool_finished(
            "c1",
            true,
            r#"{"status":"background_running","background_task_id":"exec_task_1"}"#,
            Some("exec_task_1"),
        );

        let events = store.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].background_task_id.as_deref(), Some("exec_task_1"));
    }

    #[test]
    fn visual_evidence_is_a_separate_nonterminal_gapless_frame() {
        use desk_agent_protocol::visual_evidence::{
            VISUAL_EVIDENCE_SCHEMA_VERSION, VisualEvidenceFrame, VisualEvidencePhase,
            VisualEvidenceStatus,
        };

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::starting_at(sink, "req-1", 7);
        let evidence = VisualEvidenceFrame {
            frame_observation: None,
            schema_version: VISUAL_EVIDENCE_SCHEMA_VERSION,
            evidence_id: "evidence-1".into(),
            conversation_id: "conversation-1".into(),
            focus_input_revision: 2,
            turn_id: "turn-1".into(),
            tool_call_id: "call-1".into(),
            frame_id: "frame-1".into(),
            phase: VisualEvidencePhase::Observation,
            status: VisualEvidenceStatus::Available,
            captured_at_unix_ms: 100,
            expires_at_unix_ms: Some(200),
            device_id: "device-1".into(),
            display_summary: None,
            application_summary: None,
            content: None,
            digest_sha256: None,
            size_bytes: 3,
            media_type: Some("image/png".into()),
            preview_data_url: Some("data:image/png;base64,AQID".into()),
        };
        bridge.on_visual_evidence(&evidence);
        bridge.on_tool_finished("call-1", true, "captured", None);

        let events = store.borrow();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 7);
        assert_eq!(events[0].kind, AgentEventKind::VisualEvidence);
        assert_eq!(events[0].visual_evidence.as_ref(), Some(&evidence));
        assert!(!events[0].is_terminal());
        assert_eq!(events[1].seq, 8);
    }

    /// An injected provenance is stamped onto the terminal `Answer` frame so the
    /// AI-generated diagnosis answer carries a machine-readable marking.
    #[test]
    fn answer_frame_carries_injected_provenance() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "req-1");
        b.set_provenance(AiProvenance::stamp(
            None,
            Some("2026-07-14T00:00:00Z".into()),
        ));
        b.on_answer_committed("all good");
        let ev = store.borrow();
        let prov = ev[0]
            .provenance
            .as_ref()
            .expect("answer frame carries the injected provenance");
        assert_eq!(
            prov.marking_scheme.as_deref(),
            Some(desk_agent_protocol::provenance::AI_MARKING_SCHEME_V1)
        );
    }

    /// With no provenance injected, the answer frame simply omits it (the frame
    /// kind still marks it AI; a missing marking never downgrades it).
    #[test]
    fn answer_frame_without_provenance_omits_it() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "req-1");
        b.on_answer_committed("all good");
        assert!(store.borrow()[0].provenance.is_none());
    }

    /// A mutating tool's approval wait flags `awaiting_approval` on its
    /// `ToolStarted` frame (a read start does not).
    #[test]
    fn awaiting_approval_sets_the_flag() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "r");
        b.on_awaiting_approval("command_run", "c1", r#"{"command":"uptime"}"#);
        let ev = store.borrow();
        assert_eq!(ev[0].kind, AgentEventKind::ToolStarted);
        assert_eq!(ev[0].tool_name.as_deref(), Some("command_run"));
        assert_eq!(
            ev[0].tool_arguments_json.as_deref(),
            Some(r#"{"command":"uptime"}"#)
        );
        assert!(ev[0].awaiting_approval);
    }

    /// Text deltas become `Partial` frames; empty deltas are dropped.
    #[test]
    fn text_deltas_become_partials_and_skip_empty() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "r");
        b.on_text_delta("Port ");
        b.on_text_delta("");
        b.on_text_delta("8080 busy");
        let ev = store.borrow();
        assert_eq!(ev.len(), 2);
        assert!(ev.iter().all(|e| e.kind == AgentEventKind::Partial));
        assert_eq!(ev[0].partial_summary.as_deref(), Some("Port "));
        assert_eq!(ev[1].partial_summary.as_deref(), Some("8080 busy"));
    }

    /// Once an answer commits, every later frame (a save-error terminal, a stray
    /// tool event) is suppressed — exactly one terminal per request.
    #[test]
    fn no_frame_after_a_committed_answer() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "r");
        b.on_answer_committed("done");
        b.error(AgentError {
            kind: AgentErrorKind::Internal,
            message: "late save failure".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        });
        b.on_tool_started("t", "c", "{}");
        b.finish_outcome(&LoopOutcome::Answered("done".into()));
        let ev = store.borrow();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].kind, AgentEventKind::Answer);
    }

    /// `finish_outcome` on a successful answer emits nothing extra.
    #[test]
    fn finish_outcome_on_answered_is_a_noop() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "r");
        b.on_answer_committed("done");
        b.finish_outcome(&LoopOutcome::Answered("done".into()));
        assert_eq!(store.borrow().len(), 1);
    }

    #[test]
    fn a_finished_tool_keeps_stream_open_for_the_model_answer() {
        let (store, sink) = recorder();
        let mut stream = StreamingTurnSink::new(sink, "forget");
        stream.on_tool_finished("memory_manage", true, "forgotten", Some("forget-call"));
        assert!(!stream.is_terminated());
        assert!(store.borrow().iter().all(|event| !event.is_terminal()));
        stream.on_answer_committed("The memory was deleted.");
        stream.finish_outcome(&LoopOutcome::Answered("The memory was deleted.".into()));
        let events = store.borrow();
        assert_eq!(events.iter().filter(|event| event.is_terminal()).count(), 1);
        assert_eq!(
            events.last().unwrap().answer.as_deref(),
            Some("The memory was deleted.")
        );
    }

    /// Every rejected outcome maps to a single terminal `Error` frame.
    #[test]
    fn finish_outcome_maps_non_answered_to_terminal_error() {
        let outcomes = [
            LoopOutcome::Truncated,
            LoopOutcome::ContextWindowExceeded,
            LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget),
            LoopOutcome::CircuitBreak(CircuitBreakReason::SameToolRepeat),
            LoopOutcome::ProtocolError(ModelTurnError::InconsistentStopReason {
                stop_reason: StopReason::EndTurn,
                tool_calls: 1,
            }),
            LoopOutcome::TurnBusy,
            LoopOutcome::SubjectRejected(SubjectMismatch::Actor),
        ];
        for outcome in outcomes {
            let (store, sink) = recorder();
            let mut b = StreamingTurnSink::new(sink, "r");
            b.finish_outcome(&outcome);
            let ev = store.borrow();
            assert_eq!(ev.len(), 1, "outcome {outcome:?} should emit one frame");
            assert_eq!(ev[0].kind, AgentEventKind::Error);
            assert!(ev[0].is_terminal());
            assert!(ev[0].error.is_some());
        }
    }

    /// The classified error kinds carry the right retryable / kind for the UI.
    #[test]
    fn terminal_error_kinds_are_classified() {
        assert!(terminal_error_for(&LoopOutcome::Answered("x".into())).is_none());

        let truncated = terminal_error_for(&LoopOutcome::Truncated).unwrap();
        assert_eq!(truncated.kind, AgentErrorKind::OutputLimitExceeded);
        assert!(truncated.retryable);
        assert_eq!(
            truncated.error_code,
            Some(DeskErrorCode::AI_AGENT_RESPONSE_TRUNCATED.code())
        );

        let context = terminal_error_for(&LoopOutcome::ContextWindowExceeded).unwrap();
        assert_eq!(context.kind, AgentErrorKind::InvalidInput);
        assert!(!context.retryable);
        assert_eq!(
            context.error_code,
            Some(DeskErrorCode::AI_CONTEXT_LIMIT_EXCEEDED.code())
        );

        let busy = terminal_error_for(&LoopOutcome::TurnBusy).unwrap();
        assert_eq!(busy.kind, AgentErrorKind::SessionUnavailable);
        assert!(busy.retryable);
        assert_eq!(
            busy.error_code,
            Some(DeskErrorCode::AI_AGENT_TURN_BUSY.code())
        );

        let breaker =
            terminal_error_for(&LoopOutcome::CircuitBreak(CircuitBreakReason::StepBudget)).unwrap();
        assert_eq!(breaker.kind, AgentErrorKind::Internal);
        assert!(!breaker.retryable);
        assert_eq!(
            breaker.error_code,
            Some(DeskErrorCode::AI_AGENT_STEP_LIMIT_EXCEEDED.code())
        );

        let repeat = terminal_error_for(&LoopOutcome::CircuitBreak(
            CircuitBreakReason::SameToolRepeat,
        ))
        .unwrap();
        assert_eq!(
            repeat.error_code,
            Some(DeskErrorCode::AGENT_SAME_TOOL_REPEAT_LIMIT.code())
        );

        let subject =
            terminal_error_for(&LoopOutcome::SubjectRejected(SubjectMismatch::Device)).unwrap();
        assert_eq!(subject.kind, AgentErrorKind::PermissionDenied);
        assert!(!subject.retryable);
        assert_eq!(
            subject.error_code,
            Some(DeskErrorCode::AI_AGENT_SUBJECT_MISMATCH.code())
        );
    }

    /// A turn that starts then truncates: TurnStarted, provisional Partial,
    /// PartialDiscarded when the draft is cleared, then the terminal Error.
    #[test]
    fn truncated_turn_emits_start_then_terminal_error() {
        let (store, sink) = recorder();
        let mut b = StreamingTurnSink::new(sink, "r");
        b.turn_started("turn-1");
        b.on_text_delta("half ans");
        b.on_turn_discarded();
        b.finish_outcome(&LoopOutcome::Truncated);
        let ev = store.borrow();
        let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                AgentEventKind::TurnStarted,
                AgentEventKind::Partial,
                AgentEventKind::PartialDiscarded,
                AgentEventKind::Error,
            ]
        );
        assert_eq!(ev[2].model_step_id, Some(1));
        assert!(ev.last().unwrap().is_terminal());
    }
    #[test]
    fn provisional_partial_is_retracted_once_and_late_frames_are_ignored() {
        use desk_agent_protocol::content_safety::{ContentSafetyDecision, StreamRetractionReason};

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_text_delta("unsafe provisional text");
        bridge.on_turn_retracted(
            StreamRetractionReason::PolicyBlocked,
            Some(crate::content_safety::content_blocked_error()),
        );
        bridge.on_text_delta("late text");
        bridge.finish_outcome(&LoopOutcome::ContentRejected(ContentSafetyDecision::Block));

        let events = store.borrow();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AgentEventKind::Partial);
        assert_eq!(events[1].kind, AgentEventKind::Retracted);
        assert!(events[1].is_terminal());
        assert_eq!(
            events[1].retraction_reason,
            Some(StreamRetractionReason::PolicyBlocked)
        );
    }

    #[test]
    fn policy_failure_without_partial_uses_reasoned_error_not_retracted() {
        use desk_agent_protocol::content_safety::StreamRetractionReason;

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_turn_retracted(
            StreamRetractionReason::SafeRedirect,
            Some(crate::content_safety::content_blocked_error()),
        );

        let events = store.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::Error);
        assert_eq!(
            events[0].retraction_reason,
            Some(StreamRetractionReason::SafeRedirect)
        );
        assert!(events[0].is_terminal());
    }

    #[test]
    fn input_safe_redirect_outcome_keeps_reason_without_sink_callback() {
        use desk_agent_protocol::content_safety::{ContentSafetyDecision, StreamRetractionReason};

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.finish_outcome(&LoopOutcome::ContentRejected(
            ContentSafetyDecision::SafeRedirect,
        ));

        let events = store.borrow();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, AgentEventKind::Error);
        assert_eq!(
            events[0].retraction_reason,
            Some(StreamRetractionReason::SafeRedirect)
        );
    }

    #[test]
    fn eligibility_notices_are_not_capacity_trims() {
        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_context_adjusted("turn", crate::model_context::ContextNoticeKind::Refreshed);
        bridge.on_context_adjusted("turn", crate::model_context::ContextNoticeKind::Restricted);
        bridge.on_answer_committed("done");
        let events = store.borrow();
        assert_eq!(events[0].status.as_deref(), Some("context_refreshed"));
        assert_eq!(events[1].status.as_deref(), Some("context_restricted"));
        assert_eq!(events[0].turn_id.as_deref(), Some("turn"));
    }

    #[test]
    fn context_compressing_status_is_non_terminal_and_deduped_by_generation() {
        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_context_compressing("turn-7", 2);
        bridge.on_context_compressing("turn-7", 2);
        bridge.on_context_compacted("turn-7", 2, 9);
        let events = store.borrow();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AgentEventKind::Status);
        assert_eq!(events[0].status.as_deref(), Some("context_compressing"));
        assert_eq!(events[0].turn_id.as_deref(), Some("turn-7"));
        assert_eq!(events[0].checkpoint_generation, Some(2));
        assert!(!events[0].is_terminal());
        assert_eq!(events[1].status.as_deref(), Some("context_compacted"));
    }

    #[test]
    fn context_compacted_notice_is_non_terminal_and_deduped_by_generation() {
        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_context_compacted("turn-7", 2, 9);
        bridge.on_context_compacted("turn-7", 2, 9);
        bridge.on_answer_committed("done");

        let events = store.borrow();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, AgentEventKind::Status);
        assert_eq!(events[0].status.as_deref(), Some("context_compacted"));
        assert_eq!(events[0].turn_id.as_deref(), Some("turn-7"));
        assert_eq!(events[0].checkpoint_generation, Some(2));
        assert_eq!(events[0].covered_message_count, Some(9));
        assert!(!events[0].is_terminal());
        assert_eq!(events[1].kind, AgentEventKind::Answer);
    }

    #[test]
    fn committed_partial_precedes_tool_and_later_image_failure_is_error() {
        use desk_agent_protocol::content_safety::StreamRetractionReason;

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        bridge.on_text_delta("reviewed reasoning");
        bridge.on_partial_committed();
        bridge.on_tool_started("screenshot", "c1", "{}");
        bridge.on_turn_retracted(
            StreamRetractionReason::PolicyBlocked,
            Some(crate::content_safety::content_blocked_error()),
        );

        let events = store.borrow();
        assert_eq!(
            events.iter().map(|event| event.kind).collect::<Vec<_>>(),
            vec![
                AgentEventKind::Partial,
                AgentEventKind::PartialCommitted,
                AgentEventKind::ToolStarted,
                AgentEventKind::Error,
            ]
        );
        assert!(events.last().unwrap().is_terminal());
    }

    #[test]
    fn reasoning_stream_enforces_leading_ws_cap_projection_discard_and_step_advance() {
        use desk_agent_protocol::content_safety::StreamRetractionReason;

        let (store, sink) = recorder();
        let mut bridge = StreamingTurnSink::new(sink, "r");
        // Whitespace-only reasoning emits no frames and does not mark uncommitted stream.
        bridge.on_reasoning_delta("  \n\t");
        assert!(store.borrow().is_empty());
        assert!(bridge.verify_reasoning_projection(None));

        // First non-whitespace chunk flushes buffered leading whitespace once.
        bridge.on_reasoning_delta("step");
        assert_eq!(store.borrow().len(), 1);
        assert_eq!(store.borrow()[0].kind, AgentEventKind::ReasoningPartial);
        assert_eq!(
            store.borrow()[0].partial_summary.as_deref(),
            Some("  \n\tstep")
        );
        assert_eq!(store.borrow()[0].model_step_id, Some(1));
        assert!(bridge.verify_reasoning_projection(Some("  \n\tstep two")));
        assert!(!bridge.verify_reasoning_projection(Some("other text")));

        // Discard clears draft and advances model_step_id without terminating.
        bridge.on_turn_discarded();
        assert!(!bridge.is_terminated());
        assert_eq!(store.borrow()[1].kind, AgentEventKind::PartialDiscarded);
        assert_eq!(store.borrow()[1].model_step_id, Some(1));

        // Multi-byte cap accounts for leading whitespace and stops at UTF-8 boundary.
        let lead_ws = " ".repeat(crate::reasoning_display::MAX_BYTES - 5);
        let multibyte = "中中中"; // 9 bytes; only 1 char (3 bytes) fits
        bridge.on_reasoning_delta(&lead_ws);
        bridge.on_reasoning_delta(multibyte);
        bridge.on_reasoning_delta("ignored");
        let events = store.borrow();
        let capped = events.last().unwrap();
        assert_eq!(capped.kind, AgentEventKind::ReasoningPartial);
        assert_eq!(capped.model_step_id, Some(2));
        let payload = capped.partial_summary.as_deref().unwrap();
        assert_eq!(payload.len(), crate::reasoning_display::MAX_BYTES - 2);
        assert!(payload.ends_with('中'));
        assert!(bridge.verify_reasoning_projection(Some(payload)));
        drop(events);

        // Retraction clears uncommitted reasoning and terminates stream.
        bridge.on_turn_retracted(StreamRetractionReason::Incomplete, None);
        assert!(bridge.is_terminated());
        assert_eq!(
            store.borrow().last().unwrap().kind,
            AgentEventKind::Retracted
        );
        assert_eq!(store.borrow().last().unwrap().model_step_id, Some(2));

        // Committed step advances model_step_id without terminating.
        let (store2, sink2) = recorder();
        let mut b2 = StreamingTurnSink::new(sink2, "r2");
        b2.on_reasoning_delta("r1");
        b2.on_partial_committed();
        b2.on_model_step_committed();
        b2.on_reasoning_delta("r2");
        b2.on_answer_committed("ok");
        let evs = store2.borrow();
        assert_eq!(evs[0].model_step_id, Some(1));
        assert_eq!(evs[1].kind, AgentEventKind::PartialCommitted);
        assert_eq!(evs[1].model_step_id, Some(1));
        assert_eq!(evs[2].model_step_id, Some(2));
        assert_eq!(evs[3].kind, AgentEventKind::Answer);
    }
}
