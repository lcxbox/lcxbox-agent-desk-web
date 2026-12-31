//! The model seam: the agentic loop's abstraction over a model call.
//!
//! The loop (built on this crate) never talks a provider's wire dialect. It
//! hands a [`ModelRequest`] (conversation + advertised tools + steering) to a
//! [`ModelSeam`] and gets back a normalized [`ModelTurn`]. Each runtime supplies
//! its own implementation: the Direct runtime wraps the OpenAI/Anthropic
//! streaming adapters; the Manager runtime wraps its model dialect. Both map onto
//! the same neutral types here, so the two sides can never drift.
//!
//! `?Send`: the Direct adapters use `awc` (`!Send`) on actix's single-threaded
//! runtime, and the manager awaits the model call inline, so a non-`Send` future
//! works for both. The bound is documented here so future implementers don't
//! accidentally require `Send`.

use async_trait::async_trait;
use desk_agent_protocol::content_safety::StreamRetractionReason;
use desk_agent_protocol::{AgentError, AgentErrorKind, AgentScope};
use serde::{Deserialize, Serialize};

use crate::chat::{ChatMessage, ModelTurn, TokenUsage, ToolCall, ToolChoice, ToolSpec};
use crate::goal::GoalUsage;
use crate::model_context::PinnedContextPolicy;
use crate::model_profile::ModelUseCase;
use crate::prompt::ResponseFormatSpec;
use crate::session::{PersistedAgentSession, SubjectMismatch};

/// Host-only permit authorizing a single pending current-input message to be
/// projected into an `Agent` model request while its safety review runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeculativeCurrentInputPermit {
    pub message_id: String,
    pub input_revision: u64,
    pub lease_token: String,
}

/// Explicit settlement outcome for a delegated model or tool reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegationCallSettlement {
    Known(GoalUsage),
    Unknown,
    SpeculativeAborted,
}

/// A model request in neutral terms: the conversation, the tools the model may
/// call, how it is steered toward them, and the requested response format. The
/// wire shape (OpenAI vs Anthropic) is the [`ModelSeam`] implementation's concern.
#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// Local preparation clock shared by candidate views, never sent to the provider.
    pub timing: crate::request_timing::RequestTiming,
    /// Host-only selected-source manifest; the physical receipt gate mints the
    /// actual send authorization. Never serialized as a provider parameter.
    pub agent_data: Option<Box<crate::ai_agent::seam::AgentModelDataManifest>>,
    /// Pure preparation receipt, never a provider parameter or durable authority.
    pub preparation: Option<Box<crate::model_preparation::ModelRequestPreparation>>,
    /// Stable server identity for one compression source range.
    pub compression_identity: Option<String>,
    /// Original publication purpose; never serialized into the provider body.
    pub issue_reply: Option<Box<crate::issue_reply::ReplyModelCall>>,
    /// Host-only observation lineage; never serialized into the provider body.
    pub observation: Option<crate::model_observability::ObservationContext>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    /// Requirements derived from the server-authoritative metadata of the tools
    /// advertised in this request. Keeping this explicit prevents provider seams
    /// from guessing security properties from model-facing tool names.
    pub tool_requirements: crate::model_capability::ModelRequirements,
    pub tool_choice: ToolChoice,
    pub response_format: ResponseFormatSpec,
    /// Purpose used to resolve the configured probe/runtime output budget.
    pub use_case: ModelUseCase,
    /// Optional business hard cap. This may only narrow the configured runtime
    /// limit; probe requests must leave it unset.
    pub caller_output_hard_cap: Option<i64>,
    /// Frozen host-only aliases allocated before the durable request boundary.
    pub context_conversation_id: Option<String>,
    pub pinned_source_context_key: Option<crate::replay::SourceContextKey>,
    pub ui_references: Option<crate::ui_references::UiReferenceState>,
    /// Derived locators for existing results, not serialized into the wire body.
    pub result_locators: Vec<crate::result_model_ids::ResultLocator>,
    pub thinking_prefix: Option<crate::thinking_context::ThinkingPrefixState>,
    pub protected_replay_message_ids: std::collections::BTreeSet<String>,
    pub native_tools: Option<Box<crate::native_tools::NativeTools>>,
    pub previous_cache_projection: Option<crate::prompt_cache::WireObservation>,
    /// Trusted admission receipt carried to the audited provider boundary. It
    /// never becomes a wire parameter or a model-controlled tool argument.
    pub delegation_call: Option<crate::subagent::reservation::DelegationCallReservation>,
    /// Host-only platform credential rules taken when the request is built;
    /// preparation, cost and the wire body all redact with this one snapshot.
    pub custom_redaction: std::sync::Arc<crate::redaction::CustomRules>,
    /// Host-only values of the owner's secrets bound to this conversation,
    /// frozen with `custom_redaction`; the egress projection puts their
    /// placeholders back. Never serialized.
    pub known_secrets: std::sync::Arc<crate::redaction::KnownSecrets>,
    /// Host-only current definitions for model ingress. Never sent or budgeted.
    pub recovery_tools: Option<std::sync::Arc<[crate::registry::RegisteredTool]>>,
    /// Host-only: every tool-call id the session's conversation holds. A
    /// response repeating one gets a fresh id at the host's ingress
    /// ([`crate::tool_call_ids`]). Never serialized.
    pub issued_call_ids: std::collections::BTreeSet<String>,
    /// Host-only full conversation snapshot populated only when a checkpoint
    /// summary is adopted, so `ModelEgressPolicy::authorize_request` can
    /// authorize post-checkpoint `UntrustedOutput` completions against their
    /// covered issuing tool calls. Never serialized.
    pub authorization_history: Option<std::sync::Arc<[ChatMessage]>>,
    /// Host-only permit allowing one deferred-review input message to enter
    /// a speculative `ModelUseCase::Agent` call. Never serialized.
    pub speculative_input_permit: Option<SpeculativeCurrentInputPermit>,
}

/// Content-free size and cardinality measurements captured immediately before
/// an agent model request. Text, ids, tool names, arguments, paths and provider
/// errors are intentionally unrepresentable here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelRequestProjectionMetrics {
    pub static_instruction_bytes: u64,
    pub runtime_context_bytes: u64,
    pub definition_revision: u64,
    pub message_count: u64,
    pub message_json_bytes: u64,
    pub advertised_tool_count: u64,
    pub advertised_tool_json_bytes: u64,
    pub capability_registry_count: u64,
    pub runtime_ready_count: u64,
    pub permission_candidate_count: u64,
    pub capability_catalog_utf8_bytes: u64,
    pub capability_index_utf8_bytes: u64,
    pub loaded_capability_detail_utf8_bytes: u64,
    pub loaded_capability_count: u64,
    /// Provider tools that passed the current authority/execution-state gate
    /// before progressive-disclosure working-set filtering.
    pub authorized_provider_tool_count: u64,
    pub conversation_message_count: u64,
    pub session_snapshot_json_bytes: u64,
    pub context_attachment_count: u64,
    pub task_status_item_count: u64,
    pub permission_request_count: u64,
    pub pending_work_trigger_count: u64,
    pub unresolved_execution_fact_count: u64,
}

impl ModelRequest {
    pub fn validate_delegation_call(&self) -> Result<(), AgentError> {
        let Some(receipt) = &self.delegation_call else {
            return Ok(());
        };
        receipt.validate().map_err(crate::subagent::invalid)?;
        let expected = match self.use_case {
            ModelUseCase::ContextCompression => {
                crate::subagent::reservation::DelegationCallKind::ContextSummary
            }
            ModelUseCase::Approval => {
                crate::subagent::reservation::DelegationCallKind::ApprovalReview
            }
            ModelUseCase::Safety => crate::subagent::reservation::DelegationCallKind::SafetyReview,
            ModelUseCase::Agent | ModelUseCase::Completion | ModelUseCase::ConversationTitle => {
                crate::subagent::reservation::DelegationCallKind::Model
            }
            _ => {
                return Err(crate::subagent::invalid(
                    "this model purpose has no delegation admission",
                ));
            }
        };
        if receipt.kind != expected
            || match self.caller_output_hard_cap {
                Some(cap) => cap <= 0,
                None => {
                    self.use_case != ModelUseCase::Approval || receipt.review_authority.is_none()
                }
            }
            || self
                .caller_output_hard_cap
                .is_some_and(|cap| cap as u64 > receipt.upper.tokens)
        {
            return Err(crate::subagent::invalid(
                "model request does not match its delegation admission",
            ));
        }
        if let Some(review) = &receipt.review_authority
            && (crate::approval_review::reviewer_request_digest(self)
                .ok()
                .as_ref()
                != Some(&receipt.arguments_sha256)
                || review.request_sha256 != receipt.arguments_sha256)
        {
            return Err(crate::subagent::invalid(
                "review request differs from its frozen authority",
            ));
        }
        Ok(())
    }

    /// A tool-free request (the single-turn diagnose shape): no tools advertised,
    /// the model is free to answer in text.
    pub fn text_only(messages: Vec<ChatMessage>, response_format: ResponseFormatSpec) -> Self {
        let result_locators = crate::result_model_ids::locators(&messages);
        Self {
            observation: None,
            preparation: None,
            agent_data: None,
            timing: Default::default(),
            compression_identity: None,
            issue_reply: None,
            messages,
            tools: Vec::new(),
            tool_requirements: crate::model_capability::ModelRequirements::TEXT_ONLY,
            tool_choice: ToolChoice::Auto,
            response_format,
            use_case: ModelUseCase::Agent,
            thinking_prefix: None,
            protected_replay_message_ids: Default::default(),
            context_conversation_id: None,
            pinned_source_context_key: None,
            ui_references: None,
            result_locators,
            native_tools: None,
            previous_cache_projection: None,
            delegation_call: None,
            caller_output_hard_cap: None,
            custom_redaction: crate::redaction::custom::installed(),
            known_secrets: Default::default(),
            recovery_tools: None,
            issued_call_ids: Default::default(),
            authorization_history: None,
            speculative_input_permit: None,
        }
    }

    /// Requirements derived from the authoritative advertised-tool metadata and
    /// the actual message payload immediately before a provider call. Images are
    /// checked again on every later step so a pinned model whose capability was
    /// revoked cannot receive one.
    pub fn requirements(&self) -> crate::model_capability::ModelRequirements {
        self.tool_requirements
            .union(crate::model_capability::ModelRequirements::for_messages(
                &self.messages,
            ))
    }
}

/// Receives streaming output and lifecycle events from an agent turn as they
/// happen, so a runtime can forward them to the UI (the manager maps these onto
/// `DiagnoseEvent` tool/turn frames; the Direct runtime onto its own stream).
///
/// Text deltas are **provisional**. In enforced mode an allowed intermediate
/// tool-calling turn commits its prose with [`on_partial_committed`] before any
/// tool lifecycle event; a rejected, unavailable, truncated, or otherwise failed
/// turn uses [`on_turn_retracted`] so the UI can atomically clear uncommitted text.
/// A final answer commits through [`on_answer_committed`]. Disabled runtimes keep
/// the legacy callbacks and never emit safety-specific frames. All hooks but
/// [`on_text_delta`] default to no-ops.
/// Object-safe so a `&mut dyn TurnSink` can be passed across the seam.
///
/// [`StopReason`]: crate::chat::StopReason
/// [`on_answer_committed`]: TurnSink::on_answer_committed
/// [`on_turn_discarded`]: TurnSink::on_turn_discarded
/// [`on_text_delta`]: TurnSink::on_text_delta
pub trait TurnSink {
    fn begin_display(&mut self, _id: &str, _turn: &str, _sources: Option<&crate::openui::Sources>) {
    }
    fn finish_display(&mut self, _text: &str) {}
    fn display_answer(&mut self, _id: &str, _turn: &str, text: &str) {
        self.on_answer_committed(text)
    }
    /// A final wire-body projection is captured only by the approval observer.
    fn on_provider_request(&mut self, _body: &serde_json::Value) {}
    /// Readable final JSON received from a provider that did not stream.
    fn on_provider_json_response(&mut self, _body: &serde_json::Value) {}
    /// A typed pre-provider failure, independent of human-readable error text.
    fn on_request_not_started(&mut self, _reason: crate::model_observability::NotStartedReason) {}
    /// Readable provider reasoning, independent of opaque replay and display caps.
    fn on_reasoning_delta(&mut self, _delta: &str) {}
    /// An incremental fragment of the agent's text for the current turn
    /// (provisional until the turn commits).
    fn on_text_delta(&mut self, delta: &str);

    /// Commit provisional prose from an allowed intermediate tool-calling turn.
    /// Enforced loops invoke this only after the agent tool-call message has
    /// been persisted and before any tool or approval lifecycle event.
    fn on_partial_committed(&mut self) {}

    /// Retract provisional prose without repeating it. `error` is a fixed typed
    /// error for policy/unavailable cases and is absent for incomplete turns whose
    /// ordinary terminal error is selected by the runtime.
    fn on_turn_retracted(&mut self, reason: StreamRetractionReason, error: Option<AgentError>) {
        let _ = (reason, error);
    }

    /// Tool processing started; input validation and native dispatch are separate.
    fn on_tool_started(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        let _ = (tool_name, call_id, arguments_json);
    }

    /// Display approval progress while the runtime validates and creates a request.
    fn on_awaiting_approval(&mut self, tool_name: &str, call_id: &str, arguments_json: &str) {
        let _ = (tool_name, call_id, arguments_json);
    }

    /// A dispatched tool call produced its result; `ok` is whether it yielded a
    /// usable result (an executed/read success) rather than an error / rejection /
    /// unknown outcome.
    fn on_tool_finished(
        &mut self,
        call_id: &str,
        ok: bool,
        output: &str,
        background_task_id: Option<&str>,
    ) {
        let _ = (call_id, ok, output, background_task_id);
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
        let _ = (status, authorization);
        self.on_tool_finished(call_id, ok, output, background_task_id);
    }

    #[allow(clippy::too_many_arguments)]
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
        let _ = message_id;
        self.on_tool_outcome(
            call_id,
            ok,
            output,
            background_task_id,
            status,
            authorization,
        );
    }

    #[allow(clippy::too_many_arguments)]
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
        let _ = model_output_preview;
        self.on_tool_outcome_for_message(
            message_id,
            call_id,
            ok,
            output,
            background_task_id,
            status,
            authorization,
        );
    }

    /// Notify listeners when a committed normal Agent model turn freezes or
    /// corrects the protocol-neutral model-facing output for `message_id`.
    /// Passing `None` signals that final output reverted to raw text.
    fn on_tool_model_output(
        &mut self,
        message_id: &str,
        call_id: &str,
        model_output: Option<&str>,
    ) {
        let _ = (message_id, call_id, model_output);
    }

    /// A pixel observation that was accepted for this exact tool result. The
    /// preview is live-owner-only; durable snapshots carry metadata without it.
    fn on_visual_evidence(
        &mut self,
        evidence: &desk_agent_protocol::visual_evidence::VisualEvidenceFrame,
    ) {
        let _ = evidence;
    }

    fn on_document_preview(
        &mut self,
        preview: &desk_agent_protocol::document_conversion::DocumentPreviewFrame,
        target_ref: Option<&str>,
    ) {
        let _ = (preview, target_ref);
    }

    /// The planning turn durably created a permission request and paused before
    /// any requested tool dispatch. The UI fetches full details from session
    /// state and performs a separate trusted decision action.
    fn on_permission_requested(&mut self, request_id: &str, item_count: usize) {
        let _ = (request_id, item_count);
    }

    /// The turn committed a final natural-language answer.
    fn on_answer_committed(&mut self, text: &str) {
        let _ = text;
    }

    /// A non-capacity context adjustment was committed to the transcript.
    fn on_context_adjusted(
        &mut self,
        turn_id: &str,
        kind: crate::model_context::ContextNoticeKind,
    ) {
        let _ = (turn_id, kind);
    }

    /// The model is summarizing earlier history before this turn can continue.
    fn on_context_compressing(&mut self, turn_id: &str, generation: u32) {
        let _ = (turn_id, generation);
    }

    /// A validated checkpoint and its new raw-history floor were committed.
    fn on_context_compacted(&mut self, turn_id: &str, generation: u32, covered_message_count: u32) {
        let _ = (turn_id, generation, covered_message_count);
    }

    /// Verifies that the final canonical display reasoning matches any prefix
    /// already streamed for the current model step.
    fn verify_reasoning_projection(&self, _final_display_reasoning: Option<&str>) -> bool {
        true
    }

    /// Resets per-step streaming state and advances the model step id after a
    /// committed intermediate step (tool call or goal continuation correction).
    fn on_model_step_committed(&mut self) {}

    /// The turn was truncated (`MaxTokens` / `Other`) and discarded; any
    /// provisional text streamed for it must be dropped by the UI.
    fn on_turn_discarded(&mut self) {}
}

/// A sink that ignores all streamed output (for non-streaming callers / tests).
pub struct NullTurnSink;

impl TurnSink for NullTurnSink {
    fn on_text_delta(&mut self, _delta: &str) {}
}

/// Closed, content-free failure categories for checkpoint-compression errors,
/// metrics, and audit records. These tokens are part of the operational
/// contract: never replace one with provider text or a serialized summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextCompressionFailureKind {
    InputTooLarge,
    ProviderRejected,
    ProviderTimeout,
    Truncated,
    InvalidSchema,
    UnsafeOutput,
    SummaryTooLarge,
    ProtectedStateTooLarge,
    ProtectedReplayUnsafe,
    StaleContext,
    UnsupportedEndpoint,
    InvalidEffectiveBudget,
    AttemptExhausted,
}

impl ContextCompressionFailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InputTooLarge => "input_too_large",
            Self::ProviderRejected => "provider_rejected",
            Self::ProviderTimeout => "provider_timeout",
            Self::Truncated => "truncated",
            Self::InvalidSchema => "invalid_schema",
            Self::UnsafeOutput => "unsafe_output",
            Self::SummaryTooLarge => "summary_too_large",
            Self::ProtectedStateTooLarge => "protected_state_too_large",
            Self::ProtectedReplayUnsafe => "protected_replay_unsafe",
            Self::StaleContext => "stale_context",
            Self::UnsupportedEndpoint => "unsupported_endpoint",
            Self::InvalidEffectiveBudget => "invalid_effective_budget",
            Self::AttemptExhausted => "attempt_exhausted",
        }
    }
}

/// Content-free, stable context attached to a compression audit outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCompressionAuditContext {
    pub generation: u32,
    pub covered_message_count: u32,
    pub covered_from_message_id: String,
    pub covered_through_message_id: String,
    pub input_context_cost: u64,
    pub platform_context_policy_revision: u64,
    pub safety: Option<ContextCompressionSafetyAuditContext>,
}

/// Credential-free identity of the independently frozen content-safety
/// receiver: ids plus the revisions that change whenever the endpoint or model
/// changes. This is absent when content safety is disabled for the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCompressionSafetyAuditContext {
    pub connection_id: String,
    pub model_id: String,
    pub connection_revision: i64,
    pub model_profile_revision: i64,
    pub policy_revision: u64,
    pub prompt_version: String,
}

/// Provider-reported usage for the compression call. `reasoning_tokens` is a
/// diagnostic subset of output tokens on providers that expose it, so it is
/// recorded separately but never added a second time to session/billing totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextCompressionProviderUsage {
    pub tokens: TokenUsage,
    pub reasoning_tokens: Option<u64>,
}

/// Terminal checkpoint-compression audit outcome. The model seam owns provider
/// identity/call-key attribution; the loop supplies only bounded metadata and
/// token counters. Summary or prompt text is intentionally unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextCompressionAuditOutcome {
    Committed {
        context: ContextCompressionAuditContext,
        usage: ContextCompressionProviderUsage,
        summary_context_cost: u64,
        final_context_cost: u64,
    },
    Failed {
        context: Option<ContextCompressionAuditContext>,
        usage: Option<ContextCompressionProviderUsage>,
        kind: ContextCompressionFailureKind,
    },
}

/// The model call, abstracted from the wire dialect. Implementations stream text
/// deltas through `sink` and return the fully assembled, normalized [`ModelTurn`]
/// (text + tool calls + stop reason + usage).
#[async_trait(?Send)]
pub trait ModelSeam {
    /// Enable only after validating summary recovery cost and durable attempt
    /// fencing for the host, including scheduled and delegated calls.
    fn supports_summary_length_recovery(&self) -> bool {
        false
    }

    fn supports_image_input(&self) -> bool {
        false
    }
    /// Measure only the new, possibly incomplete native tool batch. This is a
    /// local rendering operation and must never admit or send the request.
    fn native_batch_tokens(&self, _request: &ModelRequest) -> Option<usize> {
        None
    }

    /// Uses the same authorization and protocol projection as the actual sender.
    /// It must not acquire admission, write audit records or make network calls.
    fn prepare_request(
        &self,
        _request: &ModelRequest,
    ) -> Result<Option<crate::model_preparation::ModelRequestPreparation>, AgentError> {
        Ok(None)
    }

    fn context_planning_options(&self) -> crate::model_context::ContextPlanningOptions {
        Default::default()
    }
    /// Uses already-resolved host metadata; this must never query storage.
    fn observation_context(
        &self,
        _use_case: ModelUseCase,
        _origin: crate::model_observability::Origin,
    ) -> Option<crate::model_observability::ObservationContext> {
        None
    }
    fn submit_deferred_observation(
        &self,
        session: &PersistedAgentSession,
        event: crate::model_observability::ObservationEvent,
    ) {
        if let Some(context) = self.observation_context(
            ModelUseCase::Agent,
            crate::model_observability::Origin::from(session.trigger_origin),
        ) {
            context.submit_raw(event);
        }
    }
    /// Effective positive output limit from the already pinned model profile.
    fn model_output_token_limit(&self, _request: &ModelRequest) -> Result<i64, AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "model seam does not expose a pinned output limit".into(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }
    /// Conservative input units for the rendered provider payload. Host-only
    /// lineage and control fields must not inflate a physical request quote.
    fn model_input_token_upper_bound(
        &self,
        _request: &ModelRequest,
    ) -> Result<Option<u64>, AgentError> {
        Ok(None)
    }
    /// An absolute server-parsed Retry-After hint from the most recent failed
    /// provider call. It is never inferred from provider error-body text.
    fn retry_after_unix_ms(&self) -> Option<u64> {
        None
    }
    /// One server-validated command completion, interpreted without old history
    /// or checkpoint compression. The transport must revalidate durable authority.
    fn command_completion_event_id(&self) -> Option<&str> {
        None
    }

    /// Exact data-egress policy for AI Agent context transformations.
    /// Ordinary diagnostic/agent seams leave this unset. A strict seam must
    /// also enforce the same policy inside `call`, before its transport starts.
    fn model_egress_policy(
        &self,
    ) -> Result<Option<crate::model_egress::ModelEgressPolicy>, AgentError> {
        Ok(None)
    }

    async fn issue_supplements(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Vec<ChatMessage>, AgentError> {
        Ok(Vec::new())
    }

    /// Resolve and pin the model/source/profile needed to build a safe history
    /// view before the provider body is rendered.
    async fn context_policy(
        &self,
        requirements: crate::model_capability::ModelRequirements,
    ) -> Result<PinnedContextPolicy, AgentError> {
        let _ = requirements;
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "model seam does not expose a pinned context policy".to_string(),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        })
    }

    /// Return the frozen, non-secret provenance of the compression provider call
    /// that just completed. Only seams that can return a checkpoint-summary
    /// policy implement this; the default fails closed.
    fn context_compression_provenance(
        &self,
        turn_id: &str,
        created_at: &str,
    ) -> Result<crate::model_context::CompressorProvenanceV1, AgentError> {
        let _ = (turn_id, created_at);
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "model seam does not expose context compression provenance".into(),
            retryable: false,
            safe_for_model: true,
            error_code: Some(
                desk_utils::error::DeskErrorCode::AI_CONTEXT_COMPRESSION_FAILED.code(),
            ),
        })
    }

    /// Low-cardinality observability callbacks. Implementations must never attach
    /// prompt, summary, message, actor, request, or credential content to metrics.
    fn on_context_compression_started(
        &self,
        _generation: u32,
        _covered_message_count: u32,
        _input_context_cost: u64,
    ) {
    }

    fn on_context_compression_succeeded(
        &self,
        _generation: u32,
        _summary_context_cost: u64,
        _final_context_cost: u64,
    ) {
    }

    fn on_context_compression_failed(&self, _kind: ContextCompressionFailureKind) {}

    /// Observe a content-free format/schema diagnostic when a compression
    /// response fails validation. Never attach user or model text.
    fn on_context_compression_format_issue(
        &self,
        _generation: u32,
        _attempt: u32,
        _issue: crate::model_context::SummaryFormatIssue,
        _output_bytes: usize,
        _had_code_fence: bool,
        _detail: &str,
    ) {
    }

    /// Persist a content-free terminal audit outcome. Implementations must be
    /// fail-open: audit storage failure cannot alter a committed checkpoint or
    /// replace the stable compression error selected by the loop.
    async fn audit_context_compression(&self, _outcome: ContextCompressionAuditOutcome) {}

    /// Whether the host consumes [`ModelRequestProjectionMetrics`]. Hosts that
    /// discard metrics unless debug logging is active return `false` to skip
    /// computing serialized message/session byte counts.
    fn collects_projection_metrics(&self) -> bool {
        true
    }

    /// Observe the bounded, content-free shape of an agent request. The callback
    /// must be fail-open and must never attach user or tool content to telemetry.
    fn on_model_request_projected(&self, _metrics: ModelRequestProjectionMetrics) {}

    /// Wait for the deferred content-safety review covering `permit`.
    async fn ensure_pending_input_reviewed(
        &self,
        _permit: &SpeculativeCurrentInputPermit,
    ) -> Result<crate::content_safety::SpeculativeInputOutcome, AgentError> {
        Ok(crate::content_safety::SpeculativeInputOutcome::Allowed)
    }

    /// Retrieve and clear the speculative input review outcome observed by this
    /// seam during the most recent call, if any.
    fn take_speculative_input_outcome(
        &self,
    ) -> Option<crate::content_safety::SpeculativeInputOutcome> {
        None
    }

    async fn call(
        &self,
        request: ModelRequest,
        sink: &mut dyn TurnSink,
    ) -> Result<ModelTurn, AgentError>;
}

/// The result of running a tool: the (already-redacted) text fed back to the
/// model, plus an optional vision image (e.g. a screenshot read tool).
///
/// Redaction is the seam implementation's responsibility — it happens before the
/// result crosses back into the loop (fail-closed; for a remote edge it happens
/// on the edge). The loop never sees un-redacted tool output.
#[derive(Debug, Clone, Default)]
pub struct ToolRunOutput {
    /// Device-confirmed lifecycle facts, separated before any content is published.
    pub ui_retirements: Vec<desk_agent_protocol::computer_use::UiRetirementTarget>,
    pub directory_registration: bool,
    pub authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    pub format: ToolOutputFormat,
    pub content: String,
    pub image_data_url: Option<String>,
    /// Live owner-UI document preview. The loop removes it before constructing
    /// durable/model-visible history.
    pub document_preview: Option<desk_agent_protocol::document_conversion::DocumentPreviewFrame>,
}

/// Content-free facts that accompany a terminal host receipt.
#[derive(Default, Debug, Copy, Clone)]
pub struct ToolDelivery {
    pub authorization: Option<desk_agent_protocol::agent_event::ToolAuthorization>,
    pub failed: bool,
    pub directory_registration: bool,
}

impl ToolRunOutput {
    pub fn delivery(&self, failed: bool) -> ToolDelivery {
        ToolDelivery {
            authorization: self.authorization,
            directory_registration: self.directory_registration,
            failed,
        }
    }
}

/// The producer declares the format; JSON-looking text is still text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ToolOutputFormat {
    #[default]
    Text,
    Json,
    Operation,
    WebDocument,
}

impl ToolOutputFormat {
    pub fn operation(output: &desk_agent_protocol::OperationOutput) -> Self {
        match crate::conversation_attachment::source::source_format(output) {
            crate::conversation_attachment::source::SourceFormat::Image => Self::Text,
            crate::conversation_attachment::source::SourceFormat::Json
            | crate::conversation_attachment::source::SourceFormat::FileText
            | crate::conversation_attachment::source::SourceFormat::TerminalText
            | crate::conversation_attachment::source::SourceFormat::Command => Self::Operation,
        }
    }
    pub fn outcome(outcome: &desk_agent_protocol::AgentOutcome) -> Self {
        match outcome {
            desk_agent_protocol::AgentOutcome::Ok(output) => Self::operation(output),
            desk_agent_protocol::AgentOutcome::Err(_) => Self::Text,
        }
    }
}

/// The immutable identity of a dispatched mutating execution, used to fence a late
/// result and to record the unknown-outcome execution state. The manager fills it
/// from the durable work item; a runtime without durable work (Direct) uses a
/// process-local `work_id` sentinel and synthetic ids.
pub type ExecIdentity = crate::session::ActionIdentity;

/// The terminal outcome of a mutating tool call's approval + execution. The seam
/// owns the whole approval → dispatch → result wait (Direct: a local oneshot
/// confirm + in-process exec; Manager: a durable work item + central approval +
/// cross-instance dispatch). The loop turns this into the conversation and the
/// execution-reconciliation state.
/// Why an execution did not run, as the model is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecReason {
    /// Fixed server text.
    Server(&'static str),
    /// Text the server built from its own values, such as policy levels.
    Generated(crate::model_content::ServerText),
    /// An AI reviewer's reason with what it saw; shown only when it can be
    /// traced in the session.
    Reviewed(Box<crate::proposal_review::provenance::AiDecisionReason>),
    /// Text a reviewer or a host produced.
    Unverified(String),
}

impl ExecReason {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Server(text) => text,
            Self::Generated(text) => text.as_str(),
            Self::Reviewed(ai) => &ai.reason,
            Self::Unverified(text) => text,
        }
    }

    /// The model-visible text `prefix` followed by this reason.
    pub fn content(&self, prefix: &'static str) -> crate::model_content::ModelContent {
        let builder = crate::model_content::ModelContent::builder().text(prefix);
        match self {
            Self::Server(text) => builder.text(text),
            Self::Generated(text) => builder.server(text),
            // Without the session the reason cannot be traced.
            Self::Reviewed(ai) => builder.content(&crate::approval_review::action_denial_content(
                crate::approval_review::ApprovalReasonCode::parse(&ai.reason_code),
            )),
            Self::Unverified(text) => {
                builder.unverified(&crate::model_content::Unverified::new(text.clone()))
            }
        }
        .build()
    }
}

impl From<ExecReason> for String {
    fn from(reason: ExecReason) -> Self {
        match reason {
            ExecReason::Server(text) => text.into(),
            ExecReason::Generated(text) => text.as_str().into(),
            ExecReason::Reviewed(ai) => ai.reason,
            ExecReason::Unverified(text) => text,
        }
    }
}

impl std::fmt::Display for ExecReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub enum ExecOutcome {
    /// Approved and executed successfully to a known, already-redacted result.
    ///
    /// `event_id` is the stable delivery id of this result when the runtime records
    /// completions durably (the manager's `work:{work_id}:done`). The loop uses it
    /// as the tool-result's `message_id`, so a later completion delivery of the same
    /// result — a foreground save that crashed before acking its consume — is
    /// recognized as already present and never appended twice. A runtime without
    /// durable completion (Direct) passes `None` and the loop mints an id.
    Executed {
        output: ToolRunOutput,
        event_id: Option<String>,
        /// Original data label already checked against the runtime's durable
        /// result receipt. When present, preserve it instead of relabeling at
        /// delivery time; it grants no implicit export permission.
        data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    },
    /// A known terminal failure, not uncertainty about an action's effects.
    /// Preserve and review its result just like `Executed`, including the
    /// original label and save-before-ack delivery contract when provided, but
    /// report failure and stop the rest of the current tool-call group.
    Failed {
        output: ToolRunOutput,
        event_id: Option<String>,
        data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    },
    /// A scheduled call exceeded automatic authority but remains within its
    /// approval ceiling. No work was dispatched and no grant was issued. The
    /// loop must durably publish this exact request and pause before returning.
    PermissionRequired {
        request: crate::dynamic_run::PermissionRequest,
    },
    /// No current grant matches this exact call in a call-time approval
    /// session. Nothing was reserved or dispatched; the loop turns the call into
    /// a permission proposal. `input_mismatch` means an active exact grant
    /// differs only in its approved input.
    GrantRequired { input_mismatch: bool },
    /// The operator rejected the command; nothing ran.
    Rejected { reason: Option<ExecReason> },
    /// The independent AI reviewer refused this exact call; nothing ran. Counted
    /// per tool so repeated refusals go to the owner instead of the reviewer.
    /// The reviewer's reason is shown to the model only when its provenance
    /// can be verified in the session.
    ReviewDenied {
        reason: Box<crate::proposal_review::provenance::AiDecisionReason>,
    },
    /// The runtime durably refused dispatch before any execution generation was
    /// recorded. This is not an operator rejection or a successful cancellation.
    NotExecuted { reason: ExecReason },
    /// The command was cancelled before it dispatched; it provably never ran. Unlike
    /// [`Rejected`](Self::Rejected) (a decision at the approval gate) this is a cancel
    /// arriving while the command was still pending, and unlike
    /// [`Unknown`](Self::Unknown) the outcome is certain: it did not run.
    Cancelled { reason: Option<ExecReason> },
    /// Approval expired before any decision; nothing ran.
    ApprovalTimeout,
    /// The command may have run but its outcome is unknown (cancel / timeout /
    /// crash after dispatch). The loop closes the conversation with a placeholder
    /// tool result and records [`ExecutionState::OutcomeUnknown`]; a late result
    /// reconciles it in place.
    ///
    /// [`ExecutionState::OutcomeUnknown`]: crate::session::ExecutionState::OutcomeUnknown
    Unknown(ExecIdentity),
    /// Approved and dispatched, but still running when the foreground wait elapsed:
    /// the command became a background task. The loop closes the tool call
    /// immediately with a task-id result (a well-formed message it never rewrites)
    /// and records [`ExecutionState::Executing`]; the real result arrives later as a
    /// completion notification appended to the conversation. Unlike
    /// [`Unknown`](Self::Unknown) the outcome is not in doubt — a result is coming —
    /// so the conversation is not degraded. Further commands remain subject to
    /// host concurrency admission and their own authorization.
    ///
    /// [`ExecutionState::Executing`]: crate::session::ExecutionState::Executing
    Dispatched(ExecIdentity),
}

/// An execution outcome and the runtime's own committed session-version change.
/// Keep the receipt even when a step after Prepare fails. It is not a refresh
/// from storage, a grant, or evidence that the action executed successfully.
#[derive(Debug)]
pub struct ExecCompletion {
    pub outcome: Result<ExecOutcome, AgentError>,
    pub version_advance: Option<crate::action_version::ActionVersionAdvance>,
}

/// One read result plus any durable session-version advance committed by the
/// runtime while dispatching it. Most read seams are immediate and return no
/// advance; a remote Provider may use the same crash-safe work/receipt path as
/// mutations without misclassifying the operation's effect.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the pre-existing completed read payload inline without a heap allocation on every read; the uncommon approval branch only adds a discriminant"
)]
pub enum ReadOutcome {
    /// A native read result or an accepted background read.
    Completed {
        output: ToolRunOutput,
        ok: bool,
        event_id: Option<String>,
        data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
        /// Present only when this exact read crossed its Adaptive foreground
        /// budget after executor acceptance. The loop records the same durable
        /// task identity used by mutation dispatches; this is not a second call.
        background_task: Option<ExecIdentity>,
    },
    /// No read was dispatched; persist the exact request and pause the run.
    PermissionRequired {
        request: crate::dynamic_run::PermissionRequest,
    },
    /// No current grant matches this exact read in a call-time approval
    /// session; nothing was reserved or dispatched. See
    /// [`ExecOutcome::GrantRequired`].
    GrantRequired { input_mismatch: bool },
    /// The independent AI reviewer refused this exact read; nothing ran. See
    /// [`ExecOutcome::ReviewDenied`].
    ReviewDenied {
        reason: Box<crate::proposal_review::provenance::AiDecisionReason>,
    },
}

#[derive(Debug)]
pub struct ReadCompletion {
    pub outcome: Result<ReadOutcome, AgentError>,
    pub version_advance: Option<crate::action_version::ActionVersionAdvance>,
}

impl WaitOutcome {
    /// Keep terminal command errors tied to the same immutable receipt as a
    /// successful completion. A non-zero process exit remains a normal result.
    pub fn command_receipt(
        original_call_id: String,
        event_id: String,
        output: ToolRunOutput,
        receipt: crate::action_result::ActionResultReceipt,
        failed: bool,
    ) -> Self {
        if failed {
            Self::FailedWithReceipt {
                action: receipt.action,
                original_call_id,
                output,
                event_id,
                data_envelope: receipt.envelope,
            }
        } else {
            Self::CompletedWithReceipt {
                action: receipt.action,
                original_call_id,
                output,
                event_id,
                data_envelope: receipt.envelope,
            }
        }
    }
}

/// The result of a model actively waiting on a background task via
/// [`wait_for_task`](ToolSeam::wait_for_task). Unlike the passive completion
/// notification the publisher injects, waiting returns an explicit status to
/// the model. Original Provider receipts retain their original call identity;
/// legacy results become the wait call's own tool result.
#[derive(Debug, Clone)]
pub enum WaitOutcome {
    /// The observer yielded to an owner adjustment. The underlying command is unchanged.
    Adjusted,
    /// The original Provider action remains unknown. Reconciliation must retain
    /// that call's existing result anchor, never the new wait call's identity.
    UnknownWithIdentity {
        action: ExecIdentity,
        original_call_id: String,
    },
    /// A strict Provider's original completion is delivered under its original
    /// call identity. The wait call gets a separate control-status result; it
    /// must not relabel or take over the Provider's durable result receipt.
    CompletedWithReceipt {
        action: ExecIdentity,
        original_call_id: String,
        output: ToolRunOutput,
        event_id: String,
        data_envelope: desk_agent_protocol::data_lineage::DataEnvelope,
    },
    /// The original Provider action has a known terminal failure. Its receipt
    /// retains the original call identity just as `CompletedWithReceipt` does;
    /// the separate wait status reports failure and stops the current group.
    FailedWithReceipt {
        action: ExecIdentity,
        original_call_id: String,
        output: ToolRunOutput,
        event_id: String,
        data_envelope: desk_agent_protocol::data_lineage::DataEnvelope,
    },
    /// The task reached a terminal result. `event_id` is the stable delivery id of
    /// the completion (the manager's `work:{work_id}:done`), so the loop keys the
    /// wait tool result on it and the background publisher's delivery of the same
    /// result dedups instead of appending a second copy. A runtime without durable
    /// completion passes `None`.
    Completed {
        output: ToolRunOutput,
        event_id: Option<String>,
    },
    /// The wait elapsed while the task was still running: it remains a background
    /// task and the model may wait again or do read-only work meanwhile.
    StillRunning,
    /// The task's outcome became unknown (recovered without a result). The loop
    /// records [`ExecutionState::OutcomeUnknown`] so a late result can still
    /// reconcile it; the conversation stays read-only until then.
    ///
    /// [`ExecutionState::OutcomeUnknown`]: crate::session::ExecutionState::OutcomeUnknown
    Unknown,
}

/// A bounded read window with an optional verified original command receipt.
#[derive(Debug, Clone)]
pub struct TaskOutputRead {
    pub output: ToolRunOutput,
    pub data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    pub completion: Option<Box<CommandCompletion>>,
}

#[derive(Debug, Clone)]
pub struct CommandCompletion {
    pub action: crate::session::ActionIdentity,
    pub original_call_id: String,
    pub failed: bool,
    pub output: ToolRunOutput,
    pub event_id: String,
    pub data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
}

/// The result of [`ToolSeam::stop_task`].
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "Returned once per stop call and consumed immediately; boxing the settled result would only add an allocation"
)]
pub enum StopTaskOutcome {
    /// The task settled within the stop wait. Its result becomes the stop
    /// call's result, keyed on the stable delivery id `event_id`; the loop
    /// acknowledges the delivery only after the whole tool-call group is
    /// saved, so the settled task starts no further automatic continuation.
    Stopped {
        action: crate::session::ActionIdentity,
        original_call_id: String,
        failed: bool,
        output: ToolRunOutput,
        event_id: String,
        data_envelope: Option<desk_agent_protocol::data_lineage::DataEnvelope>,
    },
    /// The stop intent is durable but the task has not settled yet; its
    /// result is delivered later like any background result.
    StopRequested,
}

/// Per-call context the loop hands the mutating seam: the turn's identity, the
/// session subject the durable work item is pinned to, and the authorization it is
/// minted under. The loop owns all of these (they come from the persisted session),
/// so a control end can never influence the work item's subject.
#[derive(Debug, Clone)]
pub struct ExecContext {
    /// Frozen by the loop for AI Agent, never inferred by an executor
    /// from newer input. Other surfaces retain their existing authorization path.
    pub agent_turn_fence: Option<crate::action_turn_fence::AgentTurnFence>,
    pub conversation_id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    /// The session's pinned subject actor; the work item is created under it and a
    /// later resolve re-verifies the cookie subject against it.
    pub actor_id: String,
    pub policy_revision: i64,
    pub scope: AgentScope,
    /// The control-end connection that started the turn, if any. The mutating seam
    /// routes the approval preview back to it (Direct: the local browser link;
    /// Manager: the originating browser instance). `None` on a runtime with no live
    /// control connection.
    pub connection_id: Option<String>,
}

/// Runs the loop's tools. Read tools run immediately; a mutating tool goes through
/// approval + real execution via [`confirm_and_exec`](ToolSeam::confirm_and_exec).
#[async_trait(?Send)]
pub trait ToolSeam {
    /// Only host-verified references frozen with this request may be advertised.
    async fn external_issue_access(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Vec<crate::external_tools::IssueAccess>, AgentError> {
        Ok(Vec::new())
    }

    /// Reads use the same held input and lease as the caller. They create no
    /// device authority and cannot dispatch external writes.
    async fn run_external_read(
        &self,
        _session: &PersistedAgentSession,
        _call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        Err(crate::subagent::invalid(
            "External issue reads are unavailable",
        ))
    }

    /// Only original issues with current, explicit publication authority.
    async fn issue_reply_access(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Vec<crate::external_tools::IssueAccess>, AgentError> {
        Ok(Vec::new())
    }

    /// Check the original input and current grant, then reuse its immutable
    /// artifact or supply an isolated issue workset. No model call occurs here.
    async fn issue_prepare_reply(
        &self,
        _session: &PersistedAgentSession,
        _call: &ToolCall,
    ) -> Result<crate::issue_reply::ReplyGeneration, AgentError> {
        Err(crate::subagent::invalid(
            "Original issue publication is unavailable",
        ))
    }

    /// Freeze the actual successful native model receipt under the original work.
    /// This only hands delivery off; it never adds a current-session auto trigger.
    async fn freeze_issue_reply(
        &self,
        _session: &PersistedAgentSession,
        _publication: crate::issue_reply::ReplyPublication,
        _turn: crate::chat::ModelTurn,
    ) -> Result<crate::issue_reply::ReplyToolReceipt, AgentError> {
        Err(crate::subagent::invalid(
            "Original issue publication is unavailable",
        ))
    }

    /// Project current routing metadata without expanding any device authority.
    async fn request_devices(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Vec<crate::request_devices::RequestDevice>, AgentError> {
        Ok(Vec::new())
    }

    async fn selected_command_policy(
        &self,
        _session: &PersistedAgentSession,
        _target_ref: &str,
    ) -> Result<crate::command_confirmation::CommandPolicyContext, AgentError> {
        Err(crate::subagent::invalid(
            "Selected device command policy is unavailable",
        ))
    }

    /// Use the loop's held personal input to resolve and authorize the model's
    /// target selector before dispatching a read.
    async fn run_request_device_read(
        &self,
        _session: &PersistedAgentSession,
        _call: &ToolCall,
    ) -> Result<ReadOutcome, AgentError> {
        Err(crate::subagent::invalid(
            "selected device reads are unavailable",
        ))
    }

    /// Best-effort disposal after a durable read receipt or rejection. Lost
    /// acknowledgements are bounded by the device's selection deadline.
    async fn release_terminal_output(&self, _selection_id: &str) {}

    /// Immutable selection loaded from the accepted input, not available attachments.
    /// Durable runtimes independently recheck this evidence before dispatch.
    fn original_read_context(&self) -> Option<&crate::input_read_context::ReadContextSelection> {
        None
    }
    /// Nonserialized observation only; implementations must never await storage
    /// here or use this handle as an authorization or execution requirement.
    fn observe_tool_input(
        &self,
        _call: &ToolCall,
        _observation: crate::model_observability::tool::ToolObservation,
    ) {
    }
    /// Durable Provider runtimes refresh balances before every model request.
    /// Non-Provider seams have no grant projection.
    async fn current_grant_disclosure(
        &self,
    ) -> Result<Option<crate::grant_disclosure::GrantDisclosureSnapshot>, AgentError> {
        Ok(None)
    }
    /// Resolve directory identity without enumerating it. Used only by the
    /// internal proposal tool; no file read or mutation grant is created.
    async fn resolve_directory_candidate(
        &self,
        _candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<desk_agent_protocol::computer_use::FileDirectoryResolveOutput, AgentError> {
        Err(crate::directory_tools::unavailable())
    }
    async fn resolve_request_device_directory(
        &self,
        _session: &PersistedAgentSession,
        _target_ref: &str,
        _candidate: &desk_agent_protocol::computer_use::FileDirectoryResolveParams,
    ) -> Result<
        (
            String,
            desk_agent_protocol::computer_use::FileDirectoryResolveOutput,
        ),
        AgentError,
    > {
        Err(crate::directory_tools::unavailable())
    }
    /// Internal metadata-only preflight for an exact application approval.
    /// This does not grant launch authority or start an application.
    async fn resolve_application_candidate(
        &self,
        _request: &desk_agent_protocol::application_launch::LaunchApplicationRequest,
    ) -> Result<desk_agent_protocol::application_launch::LaunchPreflightReceipt, AgentError> {
        Err(crate::directory_tools::unavailable())
    }
    async fn resolve_request_device_application(
        &self,
        _session: &PersistedAgentSession,
        _target_ref: &str,
        _request: &desk_agent_protocol::application_launch::LaunchApplicationRequest,
    ) -> Result<desk_agent_protocol::application_launch::LaunchPreflightReceipt, AgentError> {
        Err(crate::directory_tools::unavailable())
    }
    /// Internal metadata-only preflight for skill bundle materialization.
    /// Returns frozen version/digest/count metadata without reading or transferring bytes to model context.
    async fn resolve_skill_materialize_candidate(
        &self,
        _session: &PersistedAgentSession,
        _request: &crate::skill_materialize::SkillMaterializePreflightInput,
    ) -> Result<crate::skill_materialize::SkillMaterializeConfirmationBinding, AgentError> {
        Err(crate::directory_tools::unavailable())
    }
    /// Run a read-only tool call and return its redacted result. The loop has
    /// already validated that the call names an exposed read tool.
    async fn run_read(&self, call: &ToolCall) -> Result<ToolRunOutput, AgentError>;

    /// Whether this read is dispatched through a durable remote Provider path
    /// and therefore needs the same persisted action-version fence as a
    /// confirmed mutation. Immediate/local reads keep the default `false`.
    fn read_requires_version(&self, _call: &ToolCall) -> bool {
        false
    }

    /// Version-aware read execution for runtimes whose remote Provider dispatch
    /// commits durable preparation/receipt state. The default preserves the
    /// existing immediate-read contract.
    async fn run_read_versioned(
        &self,
        call: &crate::resolved_call::ResolvedCall,
        ctx: &ExecContext,
        version: Option<&crate::action_version::ActionVersion>,
    ) -> ReadCompletion {
        #[cfg(not(any(test, feature = "test-support")))]
        if call.proposal().is_some() {
            return ReadCompletion {
                outcome: Err(crate::subagent::invalid(
                    "This runtime cannot dispatch a bound action",
                )),
                version_advance: None,
            };
        }
        let _ = (ctx, version);
        ReadCompletion {
            outcome: self
                .run_read(call)
                .await
                .map(|output| ReadOutcome::Completed {
                    output,
                    ok: true,
                    event_id: None,
                    data_envelope: None,
                    background_task: None,
                }),
            version_advance: None,
        }
    }

    /// Produce source metadata for one successful read result before it is
    /// persisted or considered for model export. Default `None` keeps existing
    /// non-Agent surfaces unchanged; an information-flow-enforced surface
    /// must return a validated envelope with no implicit external destination.
    fn read_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        let _ = (call, output);
        Ok(None)
    }

    /// Approve and execute a mutating tool call, returning its terminal
    /// [`ExecOutcome`]. The loop has already validated the call names an exposed
    /// mutating tool and that no prior execution outcome is still unknown. A
    /// model-safe `Err` is turned into an error tool-result by the loop; a backend
    /// transport `Err` fails the turn. The default rejects, so a read-only runtime
    /// need not implement it.
    async fn confirm_and_exec(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
    ) -> Result<ExecOutcome, AgentError> {
        let _ = (call, ctx);
        Ok(ExecOutcome::Rejected {
            reason: Some(crate::seam::ExecReason::Server(
                "mutating execution is not supported by this runtime",
            )),
        })
    }

    /// Execute using the loop's post-save version when the runtime needs to
    /// transact on that session. A committing runtime returns only its own
    /// version advance, including on subsequent failure; all writes must still
    /// compare the original turn/input/lease and held version. The default keeps
    /// nontransactional runtimes on their existing execution path.
    async fn confirm_and_exec_versioned(
        &self,
        call: &crate::resolved_call::ResolvedCall,
        ctx: &ExecContext,
        version: Option<&crate::action_version::ActionVersion>,
    ) -> ExecCompletion {
        #[cfg(not(any(test, feature = "test-support")))]
        if call.proposal().is_some() {
            return ExecCompletion {
                outcome: Err(crate::subagent::invalid(
                    "This runtime cannot dispatch a bound action",
                )),
                version_advance: None,
            };
        }
        let _ = version;
        ExecCompletion {
            outcome: self.confirm_and_exec(call, ctx).await,
            version_advance: None,
        }
    }

    /// Run a selected-device command call under `authority`, the approval
    /// or exemption the loop resolved for it with `policy`. An exempt call is
    /// already recorded in the saved session; the runtime issues its one-shot
    /// grant in the dispatch transaction.
    async fn execute_selected_command(
        &self,
        call: &ToolCall,
        ctx: &ExecContext,
        version: Option<&crate::action_version::ActionVersion>,
        _policy: &crate::command_confirmation::CommandPolicyContext,
        _authority: &crate::command_confirmation::CommandAuthority,
    ) -> ExecCompletion {
        self.confirm_and_exec_versioned(
            &crate::resolved_call::ResolvedCall::plain(call.clone()),
            ctx,
            version,
        )
        .await
    }

    /// Label a successful mutating result before it is persisted or projected
    /// into the next model request. Mutation authorization governs the effect;
    /// it does not implicitly authorize exporting the result bytes. Enforced
    /// runtimes therefore return a validated envelope with no implicit sink.
    fn mutating_data_envelope(
        &self,
        call: &ToolCall,
        output: &ToolRunOutput,
    ) -> Result<Option<desk_agent_protocol::data_lineage::DataEnvelope>, AgentError> {
        let _ = (call, output);
        Ok(None)
    }

    /// Acknowledge that the foreground path has durably saved the result of a
    /// completion delivery, so this runtime may mark that delivery consumed and stop
    /// the background publisher from also delivering it. Called after the session
    /// save succeeds, with the delivery id the result was keyed on. Best-effort: the
    /// loop ignores the outcome, because a lost ack only means the publisher
    /// redelivers, which dedups on the same id. The default is a no-op for runtimes
    /// with no durable completion delivery (Direct / read-only).
    async fn ack_delivery(&self, event_id: &str) -> Result<(), AgentError> {
        let _ = event_id;
        Ok(())
    }

    /// Actively wait for a dispatched background task to finish, identified by its
    /// execution generation (`execution_id`) and stable task id (`exec_request_id`).
    /// The loop has validated that this identity is the session's in-flight task.
    /// Blocks up to a runtime-chosen bound, then reports whether the task completed,
    /// is still running, or became unknown. The default is not supported (a
    /// runtime without durable background tasks — Direct — runs exec synchronously,
    /// so nothing is ever left running to wait on). `session` is the turn's
    /// held snapshot: a command on a device the current request no longer
    /// admits is refused before any device query or stored result.
    async fn background_wait_task(
        &self,
        session: &crate::session::PersistedAgentSession,
        action_request_id: &str,
        execution_id: &str,
    ) -> Result<WaitOutcome, AgentError> {
        let _ = (session, action_request_id, execution_id);
        Err(unsupported_task_control("waiting for background tasks"))
    }

    /// Read the status and recent output of one command task of this
    /// session, identified by its `background_task_id`, at most `max_bytes`
    /// per stream. The runtime resolves the task from its own durable records,
    /// so a finished task still answers with its final output, and refuses a
    /// task of another conversation or on a device the turn's held `session`
    /// no longer admits. The default is not supported.
    async fn command_read_output(
        &self,
        session: &crate::session::PersistedAgentSession,
        task_id: &str,
        max_bytes: u32,
    ) -> Result<TaskOutputRead, AgentError> {
        let _ = (session, task_id, max_bytes);
        Err(unsupported_task_control("reading background task output"))
    }

    /// Durably request that one command task of this session stops, then wait
    /// a bounded time for its terminal result. Stopping only takes back an
    /// action that was already authorized, so it needs no approval. The
    /// runtime refuses a task of another conversation or on a device the
    /// turn's held `session` no longer admits, and writes the stop only while
    /// that turn still holds the conversation. The default is not supported.
    async fn command_stop(
        &self,
        session: &crate::session::PersistedAgentSession,
        task_id: &str,
    ) -> Result<StopTaskOutcome, AgentError> {
        let _ = (session, task_id);
        Err(unsupported_task_control("stopping background tasks"))
    }
}

fn unsupported_task_control(what: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::UnsupportedCapability,
        message: format!("{what} is not supported by this runtime"),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

/// Inputs to atomically claim a turn for a conversation. The subject fields pin
/// the session; the routing fields rebind the turn; `current_pdp_scope` is the
/// freshly computed authorization scope adopted at the turn boundary.
#[derive(Debug, Clone)]
pub struct ClaimTurnParams {
    pub conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    pub policy_revision: i64,
    pub current_pdp_scope: AgentScope,
    pub turn_id: String,
    pub request_id: Option<String>,
    pub connection_id: Option<String>,
    /// What caused this turn to be claimed. A control-end request is
    /// [`TriggerOrigin::User`]; a manager-fired automation turn is
    /// [`TriggerOrigin::ExecCompletion`], which the loop bars from starting new
    /// mutations. Adopted onto the session at the turn boundary.
    ///
    /// [`TriggerOrigin::User`]: crate::session::TriggerOrigin::User
    /// [`TriggerOrigin::ExecCompletion`]: crate::session::TriggerOrigin::ExecCompletion
    pub trigger_origin: crate::session::TriggerOrigin,
    pub now: String,
}

/// Why claiming a turn failed.
#[derive(Debug, Clone)]
pub enum ClaimError {
    /// A turn is already running for this conversation.
    Busy,
    /// The follow-up came from a different subject than the session was bound to.
    Subject(SubjectMismatch),
    /// The session backend failed (DB / store error).
    Backend(AgentError),
}

/// Owns the agent session's lifecycle and atomicity. The Direct runtime keeps
/// sessions in process memory (per-conversation lock); the manager persists them
/// in DB with optimistic-concurrency CAS and is the authority across instances.
#[async_trait(?Send)]
pub trait SessionSeam {
    /// Optional naming support for personal agent conversations.
    async fn conversation_title_limit(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Option<usize>, AgentError> {
        Ok(None)
    }

    async fn save_conversation_title(
        &self,
        _session: &PersistedAgentSession,
        _title: &str,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// Bind selected saved observations and temporary reads to the current request.
    async fn agent_data_request_manifest(
        &self,
        _session: &PersistedAgentSession,
        _request: &ModelRequest,
        _now_unix_ms: u64,
    ) -> Result<Option<crate::ai_agent::seam::AgentModelDataManifest>, AgentError> {
        Ok(None)
    }

    /// Platform and personal skills visible to this request, the content of
    /// versions already loaded in its input, and disabled bundled skills.
    async fn skill_catalog(
        &self,
        _session: &PersistedAgentSession,
        _request: &crate::skills::SkillCatalogRequest,
    ) -> Result<crate::skills::SkillCatalog, AgentError> {
        Ok(crate::skills::SkillCatalog::default())
    }

    /// Fresh settings and generations for new reads. Saved snapshots retain
    /// their conversation ownership.
    async fn agent_data_access(
        &self,
        _session: &PersistedAgentSession,
        _now_unix_ms: u64,
    ) -> Result<Option<crate::ai_agent::data_access::AgentDataToolAccess>, AgentError> {
        Ok(None)
    }

    fn memory(&self) -> Option<&dyn crate::ai_agent::seam::MemorySeam> {
        None
    }

    fn memory_mutation(&self) -> Option<&dyn crate::ai_agent::seam::MemoryMutationSeam> {
        None
    }

    fn conversation_search(&self) -> Option<&dyn crate::ai_agent::seam::ConversationSearchSeam> {
        None
    }

    /// Group and source-goal limits reserve the same logical provider/tool call
    /// atomically. Hosts without durable delegation leave ordinary turns on
    /// their existing limits; a child cannot run without this accounting.
    async fn reserve_delegation_call(
        &self,
        session: &PersistedAgentSession,
        _logical_id: &str,
        _kind: crate::subagent::reservation::DelegationCallKind,
        _arguments_sha256: &str,
        _upper: crate::goal::GoalUsage,
        _now: &str,
    ) -> Result<crate::subagent::reservation::CallAdmission, AgentError> {
        if session.agent_role.subagent().is_some() {
            return Err(crate::subagent::invalid(
                "durable subagent call accounting is unavailable",
            ));
        }
        Ok(crate::subagent::reservation::CallAdmission::Untracked)
    }

    async fn settle_delegation_call(
        &self,
        _reservation: &crate::subagent::reservation::DelegationCallReservation,
        _settlement: DelegationCallSettlement,
        _now: &str,
    ) -> Result<(), AgentError> {
        Err(crate::subagent::invalid(
            "durable delegation settlement is unavailable",
        ))
    }

    /// Delegation is implemented by durable central hosts. Transient runtimes
    /// leave the tools unavailable rather than emulating background work inline.
    fn subagents(
        &self,
        _session: &PersistedAgentSession,
    ) -> Option<&dyn crate::subagent::seam::SubAgentSeam> {
        None
    }

    /// Publish a whole validated batch under the current session version/lease.
    /// A transient runtime must fail explicitly rather than inline large bodies.
    async fn store_attachment_batch(
        &self,
        _session: &PersistedAgentSession,
        _attachments: &[crate::conversation_attachment::batch::PreparedAttachment],
    ) -> Result<Vec<crate::conversation_attachment::AttachmentMetadata>, AgentError> {
        Err(crate::conversation_attachment::invalid(
            "Durable attachment storage is unavailable",
        ))
    }

    async fn list_attachments(
        &self,
        _session: &PersistedAgentSession,
        _before: Option<&str>,
    ) -> Result<Vec<crate::conversation_attachment::AttachmentMetadata>, AgentError> {
        Err(crate::conversation_attachment::invalid(
            "Attachment listing is unavailable",
        ))
    }

    /// `consume` is true only for an authorized successful content consumption;
    /// replay, reference resolution and validation must leave LRU unchanged.
    async fn read_attachment(
        &self,
        _session: &PersistedAgentSession,
        _attachment_id: &str,
        _consume: bool,
    ) -> Result<crate::conversation_attachment::batch::PreparedAttachment, AgentError> {
        Err(crate::conversation_attachment::invalid(
            "Attachment reading is unavailable",
        ))
    }

    async fn delete_attachments(
        &self,
        _session: &PersistedAgentSession,
        _attachment_ids: &[String],
    ) -> Result<(), AgentError> {
        Err(crate::conversation_attachment::invalid(
            "Attachment deletion is unavailable",
        ))
    }

    async fn attachment_usage(&self, _session: &PersistedAgentSession) -> Result<u64, AgentError> {
        Err(crate::conversation_attachment::invalid(
            "Attachment usage is unavailable",
        ))
    }

    /// Returns the subset of `attachment_ids` currently marked unavailable
    /// (deleted or evicted) without reading attachment bodies.
    async fn unavailable_attachment_ids(
        &self,
        _session: &PersistedAgentSession,
        _attachment_ids: &[String],
    ) -> Result<std::collections::BTreeSet<String>, AgentError> {
        Ok(std::collections::BTreeSet::new())
    }

    /// Store verified pixels before publishing screenshot success. None is an
    /// explicitly transient runtime; durable runtimes must override this hook.
    async fn store_image(
        &self,
        _session: &PersistedAgentSession,
        _attachment: &crate::conversation_image::ImageAttachment,
        _pixels: &[u8],
    ) -> Result<bool, AgentError> {
        Ok(false)
    }

    async fn list_images(
        &self,
        _session: &PersistedAgentSession,
        _before: Option<&str>,
    ) -> Result<Vec<crate::conversation_image::ImageAttachment>, AgentError> {
        Ok(vec![])
    }

    async fn read_image(
        &self,
        _session: &PersistedAgentSession,
        _tool_call_id: Option<&str>,
        _attachment_id: Option<&str>,
    ) -> Result<ChatMessage, AgentError> {
        Err(crate::conversation_image::error(
            "Stored screenshot is unavailable",
        ))
    }

    /// Commit a scoped schedule operation and its labelled result under the current turn fence.
    async fn manage_schedule_tool(
        &self,
        _session: &mut PersistedAgentSession,
        _call: &crate::chat::ToolCall,
        _observation: crate::model_observability::tool::ToolObservation,
    ) -> Result<String, AgentError> {
        Err(crate::schedule::proposal::unavailable())
    }

    /// Save a model skill proposal and its labelled result under the current
    /// turn fence, and open its review. An error is a model-visible refusal.
    async fn skill_propose(
        &self,
        _session: &mut PersistedAgentSession,
        _call: &crate::chat::ToolCall,
        _observation: crate::model_observability::tool::ToolObservation,
    ) -> Result<String, AgentError> {
        Err(crate::skills::authoring::unavailable())
    }

    /// Persist an AI-proposed goal and its run event with the held conversation
    /// version. This creates only an owner-reviewable request, never a GoalRun.
    async fn save_goal_open_request(
        &self,
        _session: &mut PersistedAgentSession,
        _event: &crate::goal::GoalOpenRequestEvent,
    ) -> Result<(), AgentError> {
        Err(crate::goal_tools::unavailable())
    }

    /// Read an active goal for a user-authored clarification turn. This is
    /// advisory context; saving a proposal rechecks the state under the store
    /// fence before it becomes owner-reviewable.
    async fn load_goal_for_planning(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Option<crate::goal::GoalRun>, AgentError> {
        Ok(None)
    }

    /// Provide the latest completed goal identity to a new owner turn so an
    /// explicit "unfinished" reply can form a linked proposal after history
    /// compression. The model still needs the owner's current request.
    async fn load_latest_completed_goal(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<Option<crate::goal::GoalRun>, AgentError> {
        Ok(None)
    }

    /// Load specific immutable cold history chunks for `conversation_id` ordered
    /// by `chunk_seq ASC`. Hosts override this; pure in-memory seams return empty.
    async fn load_history_chunks(
        &self,
        _conversation_id: &str,
        _chunk_seqs: &[u32],
    ) -> Result<Vec<crate::session::ArchivedHistoryChunk>, AgentError> {
        Ok(Vec::new())
    }

    /// Persist a model proposal under the exact held session version/lease and
    /// advance only this transaction's state, never adopt another writer's state.
    async fn propose_directory(
        &self,
        _session: &mut PersistedAgentSession,
        _device_id: &str,
        _proposal: crate::file_scope::DirectoryProposal,
        _now_unix_ms: u64,
    ) -> Result<(), AgentError> {
        Err(crate::directory_tools::unavailable())
    }

    /// Atomically load-or-create the session for `conversation_id` and claim a
    /// turn (settled → `Running`), recomputing scope at the turn boundary,
    /// resetting the turn-level counters, and rotating the lease token. An
    /// orphaned active session whose lease has expired is recovered (settled +
    /// closed) before the claim, so a crashed turn never blocks follow-ups
    /// forever. Returns the claimed session, or a [`ClaimError`] (busy / subject
    /// mismatch / backend). Atomicity is the implementation's responsibility.
    async fn claim_turn(
        &self,
        params: ClaimTurnParams,
    ) -> Result<PersistedAgentSession, ClaimError>;

    /// Persist the session after a step (conversation growth, counters, the
    /// finishing turn-state transition), under a **fencing CAS on both the lease
    /// token and the version**: the held `session.lease_token` must still be the
    /// current owner's and the held `session.version` the latest. On success the
    /// implementation advances the stored version and writes the new value back
    /// into `session.version` so the next save CASes against it. A token mismatch
    /// (the lease was taken over by another owner) or a version conflict fails the
    /// save — the loop ends the turn rather than overwriting the new owner's work.
    async fn save(&self, session: &mut PersistedAgentSession) -> Result<(), AgentError>;

    /// Only for the first commit of an accepted main-model response.
    async fn save_response(
        &self,
        session: &mut PersistedAgentSession,
        _seen: &[crate::subagent::seen::SeenTask],
    ) -> Result<(), AgentError> {
        self.save(session).await
    }

    /// Stage or clear an asynchronous output safety review to be enqueued
    /// atomically with the immediately following `save_response` call.
    fn stage_deferred_output_review(
        &self,
        _review: Option<crate::content_safety::DeferredOutputReview>,
    ) {
    }

    /// Whether `save_response` committed a deferred output safety review for
    /// `turn_id` during this turn.
    fn has_staged_output_review_for_turn(&self, _turn_id: &str) -> bool {
        false
    }

    /// Current platform policy, sampled once per goal question.
    async fn owner_question_timeout_ms(&self) -> Result<u64, AgentError> {
        Ok(crate::goal_budget::DEFAULT_OWNER_QUESTION_TIMEOUT_MS)
    }

    /// Close the dangling tool calls of a turn that is settling as failed, so the
    /// next turn replays a well-formed history and new input is not held behind
    /// them. Hosts judge each call with the same durable records their
    /// lapsed-lease recovery uses (a dispatched command keeps a reconcilable
    /// unknown outcome) and apply [`PersistedAgentSession::recover_session`].
    /// The caller settles the turn state and terminal error afterwards and
    /// persists the session with its next save.
    async fn recover_failed_turn(
        &self,
        session: &mut PersistedAgentSession,
        now: &str,
    ) -> Result<(), AgentError> {
        session.recover_session(
            if session.execution_state.tasks().is_empty() {
                crate::session::RecoveryVerdict::NotExecuted
            } else {
                crate::session::RecoveryVerdict::InterruptedUnknown
            },
            now,
        );
        Ok(())
    }

    /// Reconciles an unresolved `Pending` owner input before persisting an
    /// inactive terminal turn state (`Idle` / `Failed`).
    /// Hosts check durable `input_verdict` and either complete stage-1 history
    /// capture + clear `Pending`, retract with policy kind, or fall back to
    /// `SafetyUnavailable`.
    async fn reconcile_pending_input_before_terminal(
        &self,
        _session: &mut PersistedAgentSession,
        _permit: &SpeculativeCurrentInputPermit,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// Settle a claimed goal segment together with its session and append-only
    /// event. Durable runtimes must perform all three writes in one transaction;
    /// the ordinary session `save` is not a substitute for this fence.
    async fn settle_goal_slice(
        &self,
        _session: &mut PersistedAgentSession,
        _end: &crate::goal::GoalSegmentEnd,
        _result_fingerprints: &[String],
        _now: &str,
    ) -> Result<(), AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "durable goal settlement is unavailable".into(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        })
    }

    /// Bind a native wait to original, server-owned tasks of this goal.
    async fn prepare_goal_work_wait(
        &self,
        _session: &PersistedAgentSession,
        _call_id: &str,
    ) -> Result<Option<crate::goal_continuation::GoalWorkWait>, AgentError> {
        Ok(None)
    }

    /// Read the current fenced goal state before every model request. The
    /// returned text and checkpoint are the fixed context, never a summary
    /// guessed from the mutable conversation tail.
    async fn load_claimed_goal(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<crate::goal::GoalRun, AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "claimed goal context is unavailable".into(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        })
    }

    /// Read the run context of the scheduled run bound to the session before
    /// every model request of its turn, from the current run and task records.
    async fn load_scheduled_run(
        &self,
        _session: &PersistedAgentSession,
    ) -> Result<crate::schedule::run_context::ScheduledRunContext, AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "scheduled run context is unavailable".into(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        })
    }

    async fn reserve_goal_budget(
        &self,
        _session: &PersistedAgentSession,
        _identity: &str,
        _upper: crate::goal::GoalUsage,
        _now: &str,
    ) -> Result<(), AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "goal budget reservation is unavailable".into(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        })
    }

    async fn settle_goal_budget(
        &self,
        _session: &PersistedAgentSession,
        _identity: &str,
        _actual: crate::goal::GoalUsage,
        _now: &str,
    ) -> Result<(), AgentError> {
        Err(AgentError {
            kind: AgentErrorKind::Internal,
            message: "goal budget settlement is unavailable".into(),
            retryable: false,
            safe_for_model: false,
            error_code: None,
        })
    }

    /// Persist a task-status projection and its append-only run event. Durable
    /// runtimes override this to commit both atomically; simple in-memory seams
    /// may use the default session-only persistence.
    async fn save_task_status_update(
        &self,
        session: &mut PersistedAgentSession,
        event: &crate::dynamic_run::TaskStatusUpdatedEvent,
    ) -> Result<(), AgentError> {
        let _ = event;
        self.save(session).await
    }

    /// Settle a turn whose explicit `final_answer == true` commit already
    /// succeeded when a concurrent newer follow-up (`N+1`) caused the outer
    /// final `save` CAS to fail. Durable runtimes reload the latest row,
    /// preserve the appended `N+1` input and `handled_input_seq == N`, release
    /// consumed attachments, and finish the turn as `Idle` without emitting
    /// `Superseded`.
    async fn settle_committed_answer(
        &self,
        session: &PersistedAgentSession,
        settled_at: &str,
    ) -> Result<bool, AgentError> {
        let _ = (session, settled_at);
        Ok(false)
    }

    /// Persist a normalized permission request and its append-only event in one
    /// transaction. The default is suitable only for in-memory test seams;
    /// durable runtimes override it so UI visibility cannot diverge from audit.
    /// Owner-configured use count for a native application scope that the
    /// server proposes from one direct UI call. Never read from model input.
    async fn application_scope_default_uses(&self) -> u32 {
        crate::permission_tools::DEFAULT_APPLICATION_SCOPE_USES
    }

    /// Returns whether the root conversation currently persists owner `NoReview`
    /// mode and this session has a direct approval origin.
    async fn session_no_review_active(&self, _session: &PersistedAgentSession) -> bool {
        false
    }

    /// Validate a scheduled run's per-call approval request against current run
    /// authority. Runtimes without run admission must not expose an approval card.
    async fn validate_task_permission_request(
        &self,
        session: &PersistedAgentSession,
        _request: &crate::dynamic_run::PermissionRequest,
        _registry: &crate::provider_registry::ProviderRegistry,
    ) -> Result<(), AgentError> {
        if session.trigger_origin == crate::session::TriggerOrigin::ScheduledTask {
            return Err(AgentError {
                kind: desk_agent_protocol::AgentErrorKind::PermissionDenied,
                message: "Task exception authority is unavailable".into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            });
        }
        Ok(())
    }

    /// Check current durable grant consumption; missing support fails closed.
    async fn permission_request_can_renew(
        &self,
        _session: &PersistedAgentSession,
        _request: &crate::dynamic_run::PermissionRequest,
    ) -> Result<bool, AgentError> {
        Ok(false)
    }

    async fn save_permission_request(
        &self,
        session: &mut PersistedAgentSession,
        event: &crate::dynamic_run::PermissionRequestedEvent,
    ) -> Result<(), AgentError> {
        let _ = event;
        self.save(session).await
    }

    /// Save every request of one approval group and its events in one
    /// transaction. A request that fails its per-request authority or
    /// validation check fails the whole save with
    /// `PERMISSION_GROUP_MEMBER_REJECTED`; other failures fail the turn.
    /// Report calls the model guard found without a result before a model
    /// request. Each is already closed with a "no result was recorded" result;
    /// this is a defect report for the host's error log, never a turn failure.
    fn report_step_result_missing(&self, conversation_id: &str, call_ids: &[String]) {
        let _ = (conversation_id, call_ids);
    }

    async fn save_permission_request_group(
        &self,
        session: &mut PersistedAgentSession,
        events: &[crate::dynamic_run::PermissionRequestedEvent],
    ) -> Result<(), AgentError> {
        let _ = events;
        self.save(session).await
    }

    /// Return the latest durable user-input revision for the run. Runtimes that
    /// do not support concurrent durable follow-ups return `None`.
    async fn latest_input_revision(
        &self,
        conversation_id: &str,
    ) -> Result<Option<u64>, AgentError> {
        let _ = conversation_id;
        Ok(None)
    }

    async fn project_input_snapshots(
        &self,
        _session: &mut crate::session::PersistedAgentSession,
        _now: u64,
    ) -> Result<bool, AgentError> {
        Ok(false)
    }

    /// Check the same durable snapshot for supersession and directory revocation.
    async fn model_input_revision(
        &self,
        expected: &crate::session::PersistedAgentSession,
    ) -> Result<Option<u64>, AgentError> {
        self.latest_input_revision(&expected.conversation_id).await
    }

    /// Settle an active read-only turn that was superseded by newer durable
    /// input. Durable runtimes merge any completed read results, close unstarted
    /// calls, preserve the newer user messages, and append a Superseded event in
    /// one fenced transaction. Returns false if the revision did not advance or
    /// the stale owner no longer owns the lease.
    async fn settle_superseded(
        &self,
        stale_session: &PersistedAgentSession,
        now: &str,
    ) -> Result<bool, AgentError> {
        let _ = (stale_session, now);
        Ok(false)
    }

    /// Renew the lease for an active turn: extend its deadline if `lease_token` is
    /// still the current owner's and the turn is still active. It **never** bumps
    /// the version (so a concurrent [`save`](Self::save) is unaffected) and is a
    /// no-op once the session settles. A token mismatch / settled session returns
    /// an error so a background renewer stops. The default is a no-op for runtimes
    /// (and test stubs) that do not lease.
    async fn heartbeat(
        &self,
        conversation_id: &str,
        lease_token: u64,
        now: &str,
    ) -> Result<(), AgentError> {
        let _ = (conversation_id, lease_token, now);
        Ok(())
    }
}

/// Starts a background lease-renewal ticker for one active turn. The core has no
/// timer/runtime, so each runtime supplies it; the loop starts it right after a
/// successful claim (with the claimed `lease_token`) and drops the returned guard
/// when the turn settles, stopping renewal.
pub trait LeaseHeartbeat {
    /// Begin periodically calling [`SessionSeam::heartbeat`] for this turn until the
    /// returned guard is dropped.
    fn start(&self, conversation_id: String, lease_token: u64) -> Box<dyn HeartbeatGuard>;

    /// Whether every attempted renewal for this turn has succeeded. A runtime
    /// with a real lease flips this false at the first renewal error; the turn
    /// then sends no further summary or model request and dispatches no tool,
    /// even when no competing owner has taken over yet.
    fn is_healthy(&self) -> bool {
        true
    }

    /// Recheck durable cancellation/lease ownership at an execution boundary.
    /// Ordinary sessions use the local health flag; scheduled runtimes validate
    /// their occurrence and session together. This is not tool dispatch authority.
    fn check_current(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + '_>> {
        Box::pin(async move { self.is_healthy() })
    }
}

/// Opaque handle whose `Drop` stops the lease-renewal ticker started by
/// [`LeaseHeartbeat::start`].
pub trait HeartbeatGuard {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatRole, ToolChoice, ToolSpec};

    #[test]
    fn registered_tool_requirement_survives_model_facing_rename() {
        let request = ModelRequest {
            observation: None,
            messages: vec![ChatMessage::text(
                "u1",
                ChatRole::User,
                "inspect the screen",
            )],
            tools: vec![ToolSpec {
                name: "renamed_screen_reader".into(),
                description: "read the current screen".into(),
                parameters_schema: serde_json::json!({"type": "object"}),
            }],
            tool_requirements: crate::model_capability::ModelRequirements::IMAGE_INPUT,
            tool_choice: ToolChoice::Auto,
            response_format: ResponseFormatSpec::None,
            use_case: ModelUseCase::Agent,
            thinking_prefix: None,
            protected_replay_message_ids: Default::default(),
            context_conversation_id: None,
            pinned_source_context_key: None,
            ui_references: None,
            result_locators: Default::default(),
            native_tools: None,
            previous_cache_projection: None,
            delegation_call: None,
            preparation: None,
            agent_data: None,
            timing: Default::default(),
            compression_identity: None,
            issue_reply: None,
            caller_output_hard_cap: None,
            custom_redaction: crate::redaction::CustomRules::none(),
            known_secrets: Default::default(),
            recovery_tools: None,
            issued_call_ids: Default::default(),
            authorization_history: None,
            speculative_input_permit: None,
        };

        assert!(request.requirements().image_input);
    }
}
