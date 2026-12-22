//! Model-agnostic AI Agent logic shared by the thin edge and central brain.
//!
//! Splitting this out of `server` lets the manager run the same prompt
//! assembly, response parsing, and result chunking as the open-source signal
//! server, so the two sides can never drift. The crate is pure
//! logic: it depends only on `desk-agent-protocol` (wire types), serde, base64,
//! sha2, and async-trait (for the [`seam`] contract). Anything with a heavy or
//! platform dependency — screenshot re-encoding, the model transport adapters —
//! stays in `server`.
//!
//! - [`prompt`]: redacted evidence → neutral chat messages (text only; the edge
//!   has already turned any screenshot into a model-ready data URL).
//! - [`chunk`]: split / reassemble a serialized remote-tool result across
//!   signaling-sized response chunks.
//! - [`chat`]: provider-agnostic chat / tool-calling contracts (messages, tools,
//!   model turn, stop-reason validation) the model adapters and agentic loop share.
//! - [`exec_classify`]: pure exec command classification (blocklist, tokenizer,
//!   template set, plus the explicit owner-interactive fallback) → a
//!   [`desk_agent_protocol::exec::CommandClassification`]
//!   plus a sealed plan draft, shared so both runtimes gate execution identically.
//! - [`seam`]: the [`ModelSeam`](seam::ModelSeam) the loop calls, abstracting the
//!   wire dialect.

pub mod action_facts;
pub mod action_result;
pub mod action_turn_fence;
pub mod action_version;
pub mod agent_approval_mode;
mod agent_data_model;
pub mod agent_loop;
#[cfg(test)]
mod agent_loop_acceptance;
pub mod agent_policy;
pub mod agentic_prompt;
pub mod ai_agent;
pub mod application_batch;
pub mod application_launch;
pub mod application_ui;
pub mod approval_cost;
pub mod approval_delegation;
pub mod approval_egress;
pub mod approval_review;
pub mod approval_usage;
pub mod background_input;
#[cfg(test)]
pub mod browser_control;
mod browser_model_ids;
pub mod capability_availability;
pub mod capability_disclosure;
pub mod capability_grant;
pub mod capability_risk;
pub(crate) mod change_handles;
pub mod chat;
pub mod chunk;
pub mod command_completion;
pub mod command_confirmation;
pub mod communication;
pub mod computer_turn;
pub mod content_safety;
pub mod context_attachment;
pub mod context_usage;
pub mod conversation_attachment;
pub mod conversation_history;
pub mod conversation_key;
pub mod conversation_title;
pub mod data_policy;
pub mod device_display;
pub mod device_privacy_prompt;
pub mod directory_review;
pub mod directory_tools;
mod document_model_ids;
pub mod document_preview;
pub mod durable_action;
pub mod dynamic_run;
pub mod edge_registry;
pub mod exec_classify;
pub mod exec_tools;
pub mod external_tools;
pub(crate) mod file_handles;
pub mod file_scope;
pub mod focus_epoch;
pub mod future;
pub mod goal;
pub mod goal_budget;
pub mod goal_continuation;
pub mod goal_projection;
pub mod goal_review;
pub mod goal_tools;
pub mod grant_disclosure;
pub mod image_input;
pub mod input_read_context;
pub mod issue_authority;
pub mod issue_events;
pub mod issue_reply;
pub mod live_context;
mod model_actions;
pub mod model_capability;
mod model_constraints;
pub mod model_content;
pub mod model_context;
pub mod model_controls;
pub mod model_egress;
pub mod model_http_error;
pub mod model_message_labels;
pub mod model_observability;
pub mod model_preparation;
pub mod model_profile;
pub mod object_context;
pub mod object_lifetime;
pub mod observation_policy;
pub mod output_contracts;
pub mod owner_question;
pub mod parser;
pub mod permission_grant;
pub mod permission_resume;
pub mod permission_tools;
pub mod prompt;
pub mod proposal_review;
pub mod provider_preflight;
pub mod provider_probe;
pub mod provider_registry;
pub mod read_tools;
pub mod reasoning_display;
pub mod redaction;
pub mod registry;
pub mod replay;
pub mod request_devices;
pub mod request_timing;
pub mod resolved_call;
pub(crate) mod result_candidates;
pub mod result_model_ids;
pub mod retry_backoff;
pub mod schedule;
pub mod seam;
pub mod search_matcher;
pub mod secret_admission;
pub mod session;
pub mod session_reclaim;
#[cfg(any(test, feature = "test-support"))]
pub mod simulated_grant;
pub mod sink_authorizer;
pub mod skill_materialize;
pub mod skill_scan;
pub mod skills;
pub mod spreadsheet_formula;
pub mod stream;
pub mod subagent;
pub mod task_status_tools;
pub mod terminal_complete;
pub mod terminal_completion_policy;
#[cfg(any(test, feature = "test-support"))]
pub mod test_timing;
mod text_parse;
pub mod tool_names;
pub mod trim;
pub mod visual_evidence;
pub mod wait_tools;
pub mod web_research;
pub mod work_directory;
pub(crate) mod work_state;

/// Default model context budget when `max_context_bytes` is unset (128 KB).
///
/// This value is retained only for upgrading legacy OSS configurations. New and
/// edited profiles must provide an explicit value and must not silently use this
/// constant as a model capability default.
pub const DEFAULT_MAX_CONTEXT_BYTES: usize = 131_072;

/// Smallest application-supported model history budget (4 KiB).
pub const MIN_MODEL_CONTEXT_BYTES: usize = 4_096;

/// Largest application-supported model history budget (16 MiB).
///
/// This is a resource-safety ceiling, not a statement about any provider's token
/// context window.
pub const MAX_MODEL_CONTEXT_BYTES: usize = 16 * 1_024 * 1_024;

/// Default circuit-breaker bound on model reasoning rounds within a single turn.
///
/// One round is one model response and may request multiple tools; the final
/// answer also consumes a round. The counter resets when a new user turn is
/// claimed.
pub const MAX_STEPS_PER_TURN: u32 = 200;
pub const MIN_STEPS_PER_TURN: u32 = 1;
pub const MAX_STEPS_PER_TURN_LIMIT: u32 = 1_000;

/// Circuit-breaker bound on how many times the **same** tool may be invoked within
/// a single turn. Text reads count each file and position separately. Turn-level like
/// [`MAX_STEPS_PER_TURN`]. Runtimes may expose an operator setting and pass a
/// value within [`MIN_SAME_TOOL_PER_TURN`]..=[`MAX_SAME_TOOL_PER_TURN_LIMIT`];
/// this constant is the fallback default.
pub const MAX_SAME_TOOL_PER_TURN: u32 = 100;
pub const MIN_SAME_TOOL_PER_TURN: u32 = 1;
pub const MAX_SAME_TOOL_PER_TURN_LIMIT: u32 = 500;

pub mod ui_model_output;
mod ui_model_tree;

pub mod conversation_image;

pub mod thinking_context;
pub mod ui_model_ids;
pub mod ui_references;
pub mod ui_retirement;

pub mod file_model_input;
pub mod model_input;
pub mod native_ids;

pub mod runtime_context;
pub mod tool_call_ids;
pub mod tool_exposure;

pub mod approval_observation;
pub mod native_tools;
pub mod prompt_cache;
