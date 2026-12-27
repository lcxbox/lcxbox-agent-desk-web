//! Bounded, explicit retrieval of older compacted turns, tool calls, bounded
//! tool results, and standalone server events from the same session.
//!
//! The complete transcript remains durable for the owner UI, but it is not sent
//! wholesale to the model. This BaseTool pages backward or around cited `msgN`
//! handles, enforces ordinary model-egress authorization and per-message
//! decision provenance, redacts all fields before truncation, packs pages within
//! framed response budgets, and returns approved export lineage envelopes.

pub(crate) mod exact;
use std::collections::HashSet;

use desk_agent_protocol::{AgentError, AgentErrorKind, data_lineage::DataEnvelope};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    chat::{ChatMessage, ChatRole, ToolCall, ToolSpec},
    model_egress::ModelEgressPolicy,
    model_message_labels::ServerResultSource,
    model_profile::ModelUseCase,
    prompt::ResponseFormatSpec,
    redaction::{CustomRules, KnownSecrets, redact_model_egress},
    registry::{RegisteredTool, ToolEffect},
    result_model_ids::ResultLocator,
    seam::ModelRequest,
    ui_references::UiReferenceState,
};

pub const MAX_HISTORY_MESSAGES_PER_CALL: usize = 20;
pub const MAX_HISTORY_RESULT_BYTES: usize = 32 * 1024;
pub const MAX_HISTORY_TOOL_RESULT_BYTES: usize = 4 * 1024;
pub const MAX_HISTORY_LOOKUPS_PER_FOCUS: u16 = 12;
pub const MAX_HISTORY_BYTES_PER_FOCUS: u64 = 128 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryInput {
    #[serde(default)]
    before_message_id: Option<String>,
    #[serde(default)]
    around_message_id: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default, deserialize_with = "explicit_bytes")]
    max_bytes: Option<usize>,
    #[serde(default)]
    include_tool_results: bool,
}

// Omission retains the host budget. An explicit null is not an integer.
fn explicit_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    usize::deserialize(deserializer).map(Some)
}

fn default_limit() -> usize {
    12
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryToolCallProjection {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessageProjection {
    pub message_id: String,
    pub role: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<HistoryToolCallProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessageProjection>,
    pub unavailable_count: usize,
    pub availability_notice: String,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_calls: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct HistoryLoadResult {
    pub content: String,
    pub source_envelopes: Vec<DataEnvelope>,
}

#[derive(Default)]
pub struct HistoryLoadContext<'a> {
    pub ui_references: Option<&'a UiReferenceState>,
    pub result_locators: &'a [ResultLocator],
    pub custom_redaction: Option<&'a CustomRules>,
    pub known_secrets: Option<&'a KnownSecrets>,
    pub call_id: &'a str,
    pub max_response_bytes: Option<usize>,
    pub remaining_calls: Option<u16>,
}

pub fn conversation_history_tool_registry() -> Vec<RegisteredTool> {
    vec![RegisteredTool {
        spec: ToolSpec {
            name: crate::tool_names::CONVERSATION_READ_ATTACHMENT.into(),
            description: "Read an immutable attachment from this conversation by attachment_id. When a tool result is externalized, read it before interpreting its content or taking dependent actions. Owner-uploaded files and images listed in the work_state owner-uploaded files section can be read with this tool (current-turn images are also attached directly to the user message; omit query/paging for images). JSON supports original ordered pages, never search; narrow the source tool's parameters for filtered JSON. Without query, a page returns content: one contiguous text that starts at content.start_line (a non-zero content.byte_offset_in_line continues a line split by the previous page) and fills up to max_bytes; pass the returned cursor to continue. Text supports a single-line regex query and symmetric context_lines, returned as numbered lines; each page reports total_lines stored. A source_truncated part holds only the beginning of the source output, so its end is not stored. Images return historical pixels, never fresh desktop observations. Deleted or automatically evicted contents cannot be recovered; never repeat a side effect to recreate them. After you use a page, its body may become a short receipt when you answer, settle a goal segment, submit a yielding child report, or need room before summarization. Reopen the attachment if you need the body again. Rereading requires an available attachment and remaining read budget.".into(),
            parameters_schema: json!({"type":"object", "required":["attachment_id"], "properties":{
                "attachment_id":{"description":"Copy the attachment_id shown in the result, such as att3.","type":"string","minLength":1,"maxLength":256},
                "cursor":{"type":"string"},
                "query":{"description":"Text attachments only. Omit for JSON and images. Rust regex by default, regex=false for literal text.","type":"string","minLength":1,"maxLength":1024},
                "regex":{"type":"boolean","default":true,"x-canonical-omit-default":true},
                "case_sensitive":{"type":"boolean","default":true,"x-canonical-omit-default":true},
                "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "context_lines":{"type":"integer","minimum":0,"maximum":10},
                "max_bytes":{"type":"integer","minimum":4,"maximum":32768,"default":32768}},
                "additionalProperties":false}),
        },
        required_device_capability: None,
        effect: ToolEffect::ConversationHistory,
    }, RegisteredTool {
        spec: ToolSpec {
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            description: "Use result_message_id=msgN to retrieve a saved result without repeating work, or file_index=true for compacted file sources. Repeat the selection with cursor. Field queries use regex by default, regex=false is literal. Otherwise load one bounded page of older compacted turns (and optionally tool calls, bounded results, and standalone events with include_tool_results=true) from this conversation. Pass around_message_id (e.g. msg4 from the summary or work_state) or before_message_id (mutually exclusive). When verifying historical tool arguments or outputs, set include_tool_results=true with a sufficient limit (up to 20).".into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "result_message_id":{"type":"string","pattern":"^msg[0-9]+$"},
                    "file_index":{"type":"boolean"},
                    "file":{"type":"string","description":"Restrict file_index to a file alias."},
                    "cursor":{"type":"string"},
                    "field":{"type":"string","enum":["body","stdout","stderr","terminal","entries","matches","nodes"]},
                    "query":{"type":"string","description":"Only on a selected field. Mutually exclusive with file line windows."},
                    "regex":{"type":"boolean"},
                    "case_sensitive":{"type":"boolean"},
                    "context_lines":{"type":"integer","minimum":0,"maximum":5},
                    "start_line":{"type":"integer","minimum":1},
                    "max_lines":{"type":"integer","minimum":1},
                    "max_bytes":{"type":"integer","minimum":1,"maximum":8192,"description":"For message history, caps the entire framed UTF-8 response. Omit to use the available page budget. For saved results, bounds the selected content chunk."},
                    "before_message_id": {
                        "description": "Copy a registered msgN alias shown in a history page, work_state, or summary (mutually exclusive with around_message_id).",
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 512
                    },
                    "around_message_id": {
                        "description": "Copy a registered msgN alias shown in a history page, work_state, or summary to load turns centered around it (mutually exclusive with before_message_id).",
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 512
                    },
                    "limit": {
                        "description": "Maximum number of history items in this page.",
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_HISTORY_MESSAGES_PER_CALL,
                        "default": 12
                    },
                    "include_tool_results": {
                        "description": "Include historical tool calls and bounded tool results alongside turns and standalone events.",
                        "type": "boolean",
                        "default": false
                    }
                },
                "additionalProperties": false
            }),
        },
        required_device_capability: None,
        effect: ToolEffect::ConversationHistory,
    }]
}

pub fn load_history_page(
    call: &ToolCall,
    conversation: &[ChatMessage],
    policy: Option<&ModelEgressPolicy>,
    now_unix_ms: u64,
) -> Result<HistoryLoadResult, AgentError> {
    let ctx = HistoryLoadContext {
        call_id: &call.id,
        ..Default::default()
    };
    load_history_page_bounded(call, conversation, policy, None, &ctx, now_unix_ms)
}

#[inline(never)]
pub fn load_history_page_bounded(
    call: &ToolCall,
    conversation: &[ChatMessage],
    policy: Option<&ModelEgressPolicy>,
    covered_through: Option<&str>,
    ctx: &HistoryLoadContext<'_>,
    _now_unix_ms: u64,
) -> Result<HistoryLoadResult, AgentError> {
    if call.name != crate::tool_names::CONVERSATION_LOAD_HISTORY {
        return Err(invalid("invalid history tool"));
    }
    let input: HistoryInput =
        serde_json::from_str(&call.arguments_json).map_err(|_| invalid("invalid history input"))?;
    if input
        .max_bytes
        .is_some_and(|bytes| !(1..=8192).contains(&bytes))
    {
        return Err(invalid("max_bytes must be 1..8192"));
    }
    if input.limit == 0 || input.limit > MAX_HISTORY_MESSAGES_PER_CALL {
        return Err(invalid("history limit is out of range"));
    }
    if input.before_message_id.is_some() && input.around_message_id.is_some() {
        return Err(invalid(
            "before_message_id and around_message_id are mutually exclusive",
        ));
    }

    let (selected, anchor_idx, orig_has_more) =
        select_history_window(conversation, &input, covered_through)?;
    let (authorized, unavailable_count) =
        authorize_candidates(conversation, &selected, anchor_idx, policy)?;
    let default_custom;
    let custom_redaction = match ctx.custom_redaction {
        Some(rules) => rules,
        None => {
            default_custom =
                CustomRules::compile(0, &[]).map_err(|_| invalid("invalid redaction rules"))?;
            &default_custom
        }
    };
    let default_secrets;
    let known_secrets = match ctx.known_secrets {
        Some(secrets) => secrets,
        None => {
            default_secrets = KnownSecrets::default();
            &default_secrets
        }
    };
    let prepared = prepare_authorized_candidates(
        authorized,
        input.include_tool_results,
        ctx,
        custom_redaction,
        known_secrets,
    );
    pack_history_page(
        &selected,
        prepared,
        unavailable_count,
        orig_has_more,
        input.around_message_id.is_some(),
        input.include_tool_results,
        input.max_bytes,
        ctx,
        custom_redaction,
        known_secrets,
    )
}

const AVAILABILITY_NOTICE: &str = "Unavailable history is omitted because its model authorization is missing or does not cover the current model. Do not infer omitted content; ask the user or obtain fresh authorized evidence if needed.";
const DATA_READ_PLACEHOLDER: &str =
    "[data read result omitted; re-read through the current data or attachment tool if needed]";

fn select_history_window<'a>(
    conversation: &'a [ChatMessage],
    input: &HistoryInput,
    covered_through: Option<&str>,
) -> Result<(Vec<&'a ChatMessage>, Option<usize>, bool), AgentError> {
    let display_ids = crate::goal_projection::display_summary_ids(conversation);
    let covered_end = match covered_through {
        Some(through_id) => {
            let pos = conversation
                .iter()
                .position(|message| message.message_id == through_id)
                .ok_or_else(|| invalid("active checkpoint boundary is unavailable"))?;
            pos + 1
        }
        None => conversation.len(),
    };

    match (
        input.before_message_id.as_deref(),
        input.around_message_id.as_deref(),
    ) {
        (Some(id), None) => {
            let before = conversation
                .iter()
                .position(|message| message.message_id == id)
                .ok_or_else(|| invalid("unknown history cursor"))?;
            if covered_through.is_some() && before >= covered_end {
                return Err(invalid(
                    "This message is already in your context; conversation_load_history only loads older messages covered by the checkpoint.",
                ));
            }
            let eligible = conversation[..before]
                .iter()
                .filter(|message| {
                    is_eligible_history_message(message, input.include_tool_results, &display_ids)
                })
                .collect::<Vec<_>>();
            let start = eligible.len().saturating_sub(input.limit);
            Ok((eligible[start..].to_vec(), None, start > 0))
        }
        (None, Some(id)) => {
            let anchor = conversation
                .iter()
                .position(|message| message.message_id == id)
                .ok_or_else(|| invalid("unknown history cursor"))?;
            if covered_through.is_some() && anchor >= covered_end {
                return Err(invalid(
                    "This message is already in your context; conversation_load_history only loads older messages covered by the checkpoint.",
                ));
            }
            let eligible = conversation[..covered_end]
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    is_eligible_history_message(message, input.include_tool_results, &display_ids)
                })
                .collect::<Vec<_>>();
            if eligible.is_empty() {
                Ok((Vec::new(), None, false))
            } else {
                let center = eligible
                    .iter()
                    .position(|(idx, _)| *idx >= anchor)
                    .unwrap_or(eligible.len() - 1);
                let half_before = input.limit / 2;
                let mut start = center.saturating_sub(half_before);
                let end = (start + input.limit).min(eligible.len());
                start = end.saturating_sub(input.limit);
                let window = eligible[start..end].iter().map(|(_, m)| *m).collect();
                let anchor_pos = center.checked_sub(start).filter(|pos| *pos < end - start);
                Ok((window, anchor_pos, start > 0))
            }
        }
        (None, None) => {
            let bound = if covered_through.is_some() {
                covered_end
            } else {
                conversation
                    .iter()
                    .rposition(is_visible_user_message)
                    .unwrap_or(conversation.len())
            };
            let eligible = conversation[..bound]
                .iter()
                .filter(|message| {
                    is_eligible_history_message(message, input.include_tool_results, &display_ids)
                })
                .collect::<Vec<_>>();
            let start = eligible.len().saturating_sub(input.limit);
            Ok((eligible[start..].to_vec(), None, start > 0))
        }
        (Some(_), Some(_)) => unreachable!("mutual exclusion checked above"),
    }
}

struct AuthorizedCandidate {
    selected_idx: usize,
    is_anchor: bool,
    message: ChatMessage,
    exported_envelope: Option<DataEnvelope>,
    source_tool_name: String,
    source_provider_id: String,
    was_image: bool,
    data_read: bool,
}

fn authorize_candidates(
    conversation: &[ChatMessage],
    selected: &[&ChatMessage],
    anchor_idx: Option<usize>,
    policy: Option<&ModelEgressPolicy>,
) -> Result<(Vec<AuthorizedCandidate>, usize), AgentError> {
    let history_exports = policy.map(|p| p.history_export_ids(conversation));
    let mut authorized = Vec::with_capacity(selected.len());
    let mut unavailable_count = 0usize;

    for (idx, original) in selected.iter().enumerate() {
        let mut normalized = (*original).clone();
        let was_image = !normalized.image_data_urls.is_empty();
        if was_image {
            crate::image_input::remove_image(&mut normalized);
        }
        let source_tool_name = normalized
            .data_envelope
            .as_ref()
            .map(|e| e.provenance.source_tool_name.clone())
            .or_else(|| resolve_tool_name(conversation, &normalized))
            .unwrap_or_default();
        let source_provider_id = normalized
            .data_envelope
            .as_ref()
            .map(|e| e.provenance.source_provider_id.clone())
            .unwrap_or_default();

        let exported_envelope = match (policy, history_exports.as_ref()) {
            (Some(policy), Some(exports)) => {
                let single =
                    ModelRequest::text_only(vec![normalized.clone()], ResponseFormatSpec::None);
                match policy.authorize_request_with_exports(single, exports) {
                    Ok(mut auth) => {
                        if let Some(msg) = auth.request.messages.pop() {
                            normalized = msg;
                        }
                        auth.input_envelopes.pop()
                    }
                    Err(_) => {
                        unavailable_count += 1;
                        continue;
                    }
                }
            }
            _ => match normalized.data_envelope.clone() {
                Some(envelope) if envelope.validate().is_ok() => Some(envelope),
                _ => {
                    unavailable_count += 1;
                    continue;
                }
            },
        };

        let data_read = is_protected_data_read(&normalized, &source_tool_name, &source_provider_id);
        authorized.push(AuthorizedCandidate {
            selected_idx: idx,
            is_anchor: anchor_idx == Some(idx),
            message: normalized,
            exported_envelope,
            source_tool_name,
            source_provider_id,
            was_image,
            data_read,
        });
    }
    Ok((authorized, unavailable_count))
}

fn resolve_tool_name(conversation: &[ChatMessage], message: &ChatMessage) -> Option<String> {
    let call_id = message.tool_call_id.as_deref()?;
    conversation.iter().rev().find_map(|cand| {
        (cand.role == ChatRole::Assistant)
            .then(|| {
                cand.tool_calls
                    .iter()
                    .find(|call| call.id == call_id)
                    .map(|call| call.name.clone())
            })
            .flatten()
    })
}

fn is_protected_data_read(message: &ChatMessage, tool_name: &str, provider_id: &str) -> bool {
    if message.role != ChatRole::Tool && message.role != ChatRole::UntrustedOutput {
        return false;
    }
    (crate::ai_agent::data_tools::is_data_tool(tool_name)
        && tool_name != crate::tool_names::MEMORY_MANAGE)
        || tool_name == crate::tool_names::CONVERSATION_READ_ATTACHMENT
        || tool_name == ServerResultSource::AttachmentReadReceipt.as_str()
        || matches!(
            provider_id,
            "agent-data-source" | "agent-data-result" | "agent-conversation-snapshot"
        )
}

fn prepare_authorized_candidates(
    authorized: Vec<AuthorizedCandidate>,
    include_tool_results: bool,
    ctx: &HistoryLoadContext<'_>,
    custom_redaction: &CustomRules,
    known_secrets: &KnownSecrets,
) -> Vec<AuthorizedCandidate> {
    authorized
        .into_iter()
        .map(|mut item| {
            apply_projection_and_redaction(
                &mut item.message,
                item.data_read,
                item.was_image,
                &item.source_tool_name,
                include_tool_results,
                ctx,
                custom_redaction,
                known_secrets,
            );
            item
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn apply_projection_and_redaction(
    message: &mut ChatMessage,
    data_read: bool,
    was_image: bool,
    source_tool_name: &str,
    include_tool_results: bool,
    ctx: &HistoryLoadContext<'_>,
    custom_redaction: &CustomRules,
    known_secrets: &KnownSecrets,
) {
    message.reasoning = None;
    message.normalized_inputs = Default::default();
    crate::ui_model_ids::project_model_message(
        message,
        ctx.ui_references,
        ctx.result_locators,
        ModelUseCase::Agent,
    );
    if !include_tool_results && message.role == ChatRole::Assistant {
        message.tool_calls.clear();
    }
    if data_read {
        message.replace_identifiers(DATA_READ_PLACEHOLDER.into());
    } else if was_image || source_tool_name == crate::tool_names::DESKTOP_CAPTURE_SCREEN {
        message.set_image(None);
    }
    // Redact every role (including Assistant text and tool call arguments) BEFORE
    // any truncation so split secrets cannot slip past the redactor.
    let layout = crate::file_handles::search_view::Layout::capture(message);
    redact_message_full(message, custom_redaction, known_secrets);
    if let Some(layout) = layout {
        layout.format(message, ctx.result_locators);
    }
    let tree = !data_read && crate::ui_model_tree::format(message, ctx.ui_references);
    if !data_read {
        crate::ui_model_ids::project_call_facts(message);
        if let Some(references) = ctx.ui_references {
            references.label_evidence(message);
        }
    }
    if message.role == ChatRole::Tool {
        let truncated = if tree && message.text.len() > MAX_HISTORY_TOOL_RESULT_BYTES {
            let note = if let Some(alias) = ctx
                .ui_references
                .and_then(|r| r.message_alias(&message.message_id))
            {
                format!(
                    "\n[History preview shortened. Use conversation_load_history result_message_id={alias} field=nodes.]"
                )
            } else {
                "\n[History preview shortened.]".into()
            };
            let end = message
                .text
                .floor_char_boundary(MAX_HISTORY_TOOL_RESULT_BYTES - note.len());
            let whole = message.text[..end].rfind('\n').unwrap_or(0);
            format!("{}{}", &message.text[..whole], note)
        } else {
            truncate_utf8_text(&message.text, MAX_HISTORY_TOOL_RESULT_BYTES)
        };
        message.replace_identifiers(truncated);
    }
    for call in &mut message.tool_calls {
        call.arguments_json =
            truncate_utf8_text(&call.arguments_json, MAX_HISTORY_TOOL_RESULT_BYTES);
    }
}

pub(crate) fn redact_message_full(
    message: &mut ChatMessage,
    custom_redaction: &CustomRules,
    known_secrets: &KnownSecrets,
) {
    let redacted_text = redact_model_egress(&message.text, custom_redaction, known_secrets);
    if let std::borrow::Cow::Owned(s) = redacted_text {
        message.replace_identifiers(s);
    }
    for call in &mut message.tool_calls {
        let redacted_args =
            redact_model_egress(&call.arguments_json, custom_redaction, known_secrets);
        if let std::borrow::Cow::Owned(s) = redacted_args {
            call.arguments_json = s;
        }
    }
}

fn truncate_utf8_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const ELLIPSIS: &str = "...";
    let cap = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut end = cap.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&text[..end]);
    out.push_str(ELLIPSIS);
    out
}

fn to_projection(
    item: &AuthorizedCandidate,
    include_tool_results: bool,
) -> HistoryMessageProjection {
    let msg = &item.message;
    let tool_calls = if include_tool_results && msg.role == ChatRole::Assistant {
        msg.tool_calls
            .iter()
            .map(|call| HistoryToolCallProjection {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments_json: call.arguments_json.clone(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let (tool_call_id, tool_name, tool_ok) = if msg.role == ChatRole::Tool {
        (
            msg.tool_call_id.clone(),
            (!item.source_tool_name.is_empty()).then(|| item.source_tool_name.clone()),
            msg.tool_ok,
        )
    } else {
        (None, None, None)
    };
    let (kind, source) = if matches!(msg.role, ChatRole::SystemEvent | ChatRole::UntrustedOutput) {
        (
            (!item.source_tool_name.is_empty()).then(|| item.source_tool_name.clone()),
            (!item.source_provider_id.is_empty()).then(|| item.source_provider_id.clone()),
        )
    } else {
        (None, None)
    };
    HistoryMessageProjection {
        message_id: msg.message_id.clone(),
        role: msg.role.as_str().into(),
        text: msg.text.clone(),
        tool_calls,
        tool_call_id,
        tool_name,
        tool_ok,
        kind,
        source,
    }
}

#[allow(clippy::too_many_arguments)]
fn pack_history_page(
    selected: &[&ChatMessage],
    prepared: Vec<AuthorizedCandidate>,
    unavailable_count: usize,
    orig_has_more: bool,
    anchor_first: bool,
    include_tool_results: bool,
    requested_bytes: Option<usize>,
    ctx: &HistoryLoadContext<'_>,
    custom_redaction: &CustomRules,
    known_secrets: &KnownSecrets,
) -> Result<HistoryLoadResult, AgentError> {
    let max_page_bytes = requested_bytes
        .unwrap_or(MAX_HISTORY_RESULT_BYTES)
        .min(ctx.max_response_bytes.unwrap_or(MAX_HISTORY_RESULT_BYTES));
    if prepared.is_empty() {
        let page = HistoryPage {
            messages: Vec::new(),
            unavailable_count,
            availability_notice: AVAILABILITY_NOTICE.into(),
            has_more: orig_has_more,
            next_before_message_id: selected.first().map(|m| m.message_id.clone()),
            remaining_calls: ctx.remaining_calls,
        };
        let content = serialize_and_check_fit(&page, ctx.call_id, max_page_bytes)?
            .ok_or_else(|| invalid("history page exceeds the byte limit. Increase or omit max_bytes, or omit tool results"))?;
        return Ok(HistoryLoadResult {
            content,
            source_envelopes: Vec::new(),
        });
    }

    let order = packing_order(&prepared, anchor_first);
    let mut active = vec![false; prepared.len()];
    let mut best: Option<HistoryLoadResult> = None;

    for pos in order {
        active[pos] = true;
        if let Some(built) = try_build_packed_page(
            selected,
            &prepared,
            &active,
            unavailable_count,
            orig_has_more,
            include_tool_results,
            ctx,
            custom_redaction,
            known_secrets,
            max_page_bytes,
        )? {
            best = Some(built);
        } else {
            active[pos] = false;
            if best.is_none() {
                return Err(invalid(
                    "history page exceeds the byte limit. Increase or omit max_bytes, or omit tool results",
                ));
            }
            break;
        }
    }

    best.ok_or_else(|| {
        invalid(
            "history page exceeds the byte limit. Increase or omit max_bytes, or omit tool results",
        )
    })
}

fn packing_order(prepared: &[AuthorizedCandidate], anchor_first: bool) -> Vec<usize> {
    if !anchor_first || prepared.is_empty() {
        return (0..prepared.len()).rev().collect();
    }
    let center = prepared
        .iter()
        .position(|c| c.is_anchor)
        .unwrap_or(prepared.len() / 2);
    let mut order = Vec::with_capacity(prepared.len());
    order.push(center);
    let mut step = 1usize;
    while order.len() < prepared.len() {
        if let Some(left) = center.checked_sub(step) {
            order.push(left);
        }
        if center + step < prepared.len() {
            order.push(center + step);
        }
        step += 1;
    }
    order
}

#[allow(clippy::too_many_arguments)]
fn try_build_packed_page(
    selected: &[&ChatMessage],
    prepared: &[AuthorizedCandidate],
    active: &[bool],
    unavailable_count: usize,
    orig_has_more: bool,
    include_tool_results: bool,
    ctx: &HistoryLoadContext<'_>,
    custom_redaction: &CustomRules,
    known_secrets: &KnownSecrets,
    max_page_bytes: usize,
) -> Result<Option<HistoryLoadResult>, AgentError> {
    let chosen_indices: Vec<usize> = active
        .iter()
        .enumerate()
        .filter_map(|(i, on)| on.then_some(i))
        .collect();
    if chosen_indices.is_empty() {
        return Ok(None);
    }

    // Build chronological subset and re-run decision projection on the exact
    // messages that remain in this packed slice.
    let mut slice_messages: Vec<ChatMessage> = chosen_indices
        .iter()
        .map(|&i| prepared[i].message.clone())
        .collect();
    crate::proposal_review::projection::project_history_decisions(&mut slice_messages)?;

    let mut projections = Vec::with_capacity(chosen_indices.len());
    let mut envelopes = Vec::new();
    for (&orig_pos, msg) in chosen_indices.iter().zip(slice_messages.iter_mut()) {
        let template = &prepared[orig_pos];
        if msg.text != template.message.text {
            apply_projection_and_redaction(
                msg,
                template.data_read,
                template.was_image,
                &template.source_tool_name,
                include_tool_results,
                ctx,
                custom_redaction,
                known_secrets,
            );
        }
        let mut adjusted = AuthorizedCandidate {
            selected_idx: template.selected_idx,
            is_anchor: template.is_anchor,
            message: msg.clone(),
            exported_envelope: template.exported_envelope.clone(),
            source_tool_name: template.source_tool_name.clone(),
            source_provider_id: template.source_provider_id.clone(),
            was_image: template.was_image,
            data_read: template.data_read,
        };
        if msg.text != template.message.text
            && let Some(env) = msg.data_envelope.clone()
        {
            adjusted.exported_envelope = Some(env);
        }
        projections.push(to_projection(&adjusted, include_tool_results));
        if !adjusted.data_read
            && let Some(env) = adjusted.exported_envelope
        {
            envelopes.push(env);
        }
    }

    let first_selected_idx = prepared[chosen_indices[0]].selected_idx;
    let first_authorized_selected_idx = prepared[0].selected_idx;
    let dropped_older_available = first_selected_idx > first_authorized_selected_idx;
    let (has_more, next_before_message_id) = if dropped_older_available {
        (true, Some(selected[first_selected_idx].message_id.clone()))
    } else {
        (
            orig_has_more,
            selected.first().map(|m| m.message_id.clone()),
        )
    };

    let page = HistoryPage {
        messages: projections,
        unavailable_count,
        availability_notice: AVAILABILITY_NOTICE.into(),
        has_more,
        next_before_message_id,
        remaining_calls: ctx.remaining_calls,
    };
    let Some(content) = serialize_and_check_fit(&page, ctx.call_id, max_page_bytes)? else {
        return Ok(None);
    };
    Ok(Some(HistoryLoadResult {
        content,
        source_envelopes: envelopes,
    }))
}

fn serialize_and_check_fit(
    page: &impl Serialize,
    call_id: &str,
    max_page_bytes: usize,
) -> Result<Option<String>, AgentError> {
    let content = serde_json::to_string(page).map_err(|_| invalid("history projection failed"))?;
    let framed_bytes = if call_id.is_empty() {
        content.len()
    } else {
        usize::try_from(
            crate::ai_agent::history::serialized_tool_response_bytes(call_id, &content, None)
                .map_err(|_| invalid("history projection failed"))?,
        )
        .unwrap_or(usize::MAX)
    };
    Ok(
        (content.len() <= MAX_HISTORY_RESULT_BYTES && framed_bytes <= max_page_bytes)
            .then_some(content),
    )
}

/// Exact protocol minimum framed bytes needed to settle an empty `HistoryPage`
/// (or short error response) for `call_id`.
pub(crate) fn min_settleable_history_bytes(
    call_id: &str,
    remaining_calls: Option<u16>,
) -> Result<u32, AgentError> {
    let empty_page = HistoryPage {
        messages: Vec::new(),
        unavailable_count: 0,
        availability_notice: AVAILABILITY_NOTICE.into(),
        has_more: false,
        next_before_message_id: None,
        remaining_calls,
    };
    let empty_json =
        serde_json::to_string(&empty_page).map_err(|_| invalid("history projection failed"))?;
    let empty_bytes =
        crate::ai_agent::history::serialized_tool_response_bytes(call_id, &empty_json, None)
            .map_err(|_| invalid("history projection failed"))?;
    let err_json = crate::model_input::describe_error(
        crate::tool_names::CONVERSATION_LOAD_HISTORY,
        "budget exhausted",
    );
    let err_bytes =
        crate::ai_agent::history::serialized_tool_response_bytes(call_id, &err_json, None)
            .map_err(|_| invalid("history projection failed"))?;
    Ok(empty_bytes.max(err_bytes))
}

fn is_visible_user_message(message: &ChatMessage) -> bool {
    message.role == ChatRole::User && !crate::permission_resume::is_resume_control_message(message)
}

fn is_eligible_history_message(
    message: &ChatMessage,
    include_tool_results: bool,
    display_summary_ids: &HashSet<String>,
) -> bool {
    if crate::permission_resume::is_resume_control_message(message)
        || display_summary_ids.contains(&message.message_id)
        || crate::runtime_context::is_runtime(message)
    {
        return false;
    }
    match message.role {
        ChatRole::User | ChatRole::SystemEvent | ChatRole::UntrustedOutput => true,
        ChatRole::Assistant => {
            include_tool_results
                || !message.text.trim().is_empty()
                || !message.image_data_urls.is_empty()
        }
        ChatRole::Tool => include_tool_results,
        ChatRole::System | ChatRole::ContextSummary => false,
    }
}

#[cfg(test)]
fn is_visible_history_message(message: &ChatMessage) -> bool {
    is_eligible_history_message(message, false, &HashSet::new())
}

fn invalid(message: &str) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    #[test]
    fn ui_preview_only_cuts_whole_lines_and_keeps_source_completeness() {
        let request = crate::result_model_ids::test_fixtures::ui_latest();
        let mut message = request.messages.last().unwrap().clone();
        let mut value: serde_json::Value = serde_json::from_str(&message.text).unwrap();
        let nodes = value["ReadContext"]["DesktopUiInspect"]["nodes"]
            .as_array_mut()
            .unwrap();
        let mut long = nodes[0].clone();
        long["name"] = "界".repeat(2000).into();
        nodes.push(long);
        message.replace_identifiers(value.to_string());
        let ctx = HistoryLoadContext {
            ui_references: request.ui_references.as_ref(),
            result_locators: &request.result_locators,
            ..Default::default()
        };
        apply_projection_and_redaction(
            &mut message,
            false,
            false,
            "desktop_inspect_ui",
            true,
            &ctx,
            &CustomRules::none(),
            &KnownSecrets::default(),
        );
        assert!(message.text.len() <= MAX_HISTORY_TOOL_RESULT_BYTES);
        assert!(message.text.contains("n=2 cut=0") && message.text.contains("Button current"));
        assert!(message.text.contains("History preview shortened") && !message.text.contains('界'));
    }

    #[test]
    fn attachment_query_field_discloses_json_restriction() {
        let tools = conversation_history_tool_registry();
        let read = &tools[0].spec;
        assert!(
            read.description
                .contains("JSON supports original ordered pages, never search")
        );
        assert!(
            read.parameters_schema["properties"]["query"]["description"]
                .as_str()
                .unwrap()
                .contains("Text attachments only")
        );
    }

    use desk_agent_protocol::data_lineage::DestinationIdentity;

    #[test]
    fn scheduled_control_is_not_history_or_a_new_user_boundary() {
        let original = labeled("original", ChatRole::User, "owner requirement");
        let policy = crate::model_egress::ModelEgressPolicy {
            destination: original
                .data_envelope
                .as_ref()
                .unwrap()
                .allowed_destinations[0]
                .clone(),
            selected_source_tools: BTreeSet::new(),
            export_authorization_id: "scheduled-test".into(),
            now_unix_ms: 1_000,
            byte_cap: 100_000,
            permission_resume: false,
        };
        let bridge = crate::permission_resume::authorized_scheduled_resume_message(
            "scheduled-resume-1".into(),
            &policy,
            &original,
        )
        .unwrap();
        assert!(!is_visible_user_message(&bridge));
        assert!(!is_visible_history_message(&bridge));
        assert!(is_visible_user_message(&original));
        let call = ToolCall {
            id: "history".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":5}"#.into(),
        };
        let result = load_history_page(&call, &[original, bridge], Some(&policy), 1_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        // The actual current user requirement remains the paging boundary.
        assert!(page.messages.is_empty());
        assert!(result.source_envelopes.is_empty());
    }

    #[test]
    fn history_keeps_elapsed_results_but_rejects_missing_or_wrong_destination() {
        let valid = labeled("valid", ChatRole::User, "available question");
        let destination = valid.data_envelope.as_ref().unwrap().allowed_destinations[0].clone();
        let policy = crate::model_egress::ModelEgressPolicy {
            destination,
            selected_source_tools: BTreeSet::new(),
            export_authorization_id: "test-export".into(),
            now_unix_ms: 100_000,
            byte_cap: 100_000,
            permission_resume: false,
        };
        let mut expired = labeled("expired", ChatRole::Assistant, "expired secret");
        expired
            .data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(100_000);
        let mut near = labeled("near", ChatRole::Assistant, "near-expiry secret");
        near.data_envelope
            .as_mut()
            .unwrap()
            .retention
            .expires_at_unix_ms = Some(160_000);
        let mut other = labeled("other", ChatRole::Assistant, "other-model secret");
        other.data_envelope.as_mut().unwrap().allowed_destinations =
            vec![DestinationIdentity::Model {
                connection_id: "another-gateway".into(),
                connection_revision: 2,
                model_id: "another-model".into(),
                profile_revision: 3,
            }];
        let missing = ChatMessage::text("missing", ChatRole::Assistant, "unlabeled secret");
        let mut ephemeral = labeled("ephemeral", ChatRole::Assistant, "ephemeral secret");
        ephemeral.data_envelope.as_mut().unwrap().content =
            desk_agent_protocol::data_lineage::ContentRef::EphemeralObservation {
                observation_id: "old-observation".into(),
                size_bytes: 16,
                expires_at_unix_ms: 100_000,
            };
        let conversation = vec![
            valid.clone(),
            expired,
            near,
            other,
            missing,
            ephemeral,
            labeled("current", ChatRole::User, "current question"),
        ];
        let original = serde_json::to_string(&conversation).unwrap();
        let mut call = ToolCall {
            id: "history".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":5}"#.into(),
        };
        let result = load_history_page(&call, &conversation, Some(&policy), 100_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["expired", "near", "ephemeral"]
        );
        assert_eq!(page.unavailable_count, 2);
        assert!(page.has_more);
        assert_eq!(page.next_before_message_id.as_deref(), Some("expired"));
        assert_eq!(result.source_envelopes.len(), 3);
        assert!(!result.content.contains("other-model secret"));
        assert!(!result.content.contains("unlabeled secret"));
        call.arguments_json = r#"{"limit":4,"before_message_id":"expired"}"#.into();
        let result = load_history_page(&call, &conversation, Some(&policy), 100_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        assert_eq!(page.messages[0].message_id, "valid");
        assert!(!page.has_more);
        let derived =
            crate::model_message_labels::conversation_history_result_envelope_from_envelopes(
                valid.data_envelope.as_ref(),
                &result.source_envelopes,
                "history",
                &result.content,
            )
            .unwrap()
            .unwrap();
        assert_eq!(derived.retention.expires_at_unix_ms, None);
        assert_eq!(derived.allowed_destinations, vec![policy.destination]);
        assert_eq!(serde_json::to_string(&conversation).unwrap(), original);
    }

    fn labeled(id: &str, role: ChatRole, text: &str) -> ChatMessage {
        let destination = DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let mut message = crate::model_message_labels::model_bound_user_message(
            id.into(),
            text.into(),
            destination,
        )
        .unwrap();
        message.role = role;
        message
    }

    #[test]
    fn pages_backward_before_current_user_and_omits_tool_content() {
        let conversation = vec![
            labeled("u1", ChatRole::User, "first"),
            labeled("a1", ChatRole::Assistant, "answer one"),
            ChatMessage::tool_result("secret-tool-result", "call", "must not appear"),
            labeled("u2", ChatRole::User, "current"),
        ];
        let result = load_history_page(
            &ToolCall {
                id: "history".into(),
                name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
                arguments_json: r#"{"limit":2}"#.into(),
            },
            &conversation,
            None,
            0,
        )
        .unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        assert_eq!(
            page.messages
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            ["u1", "a1"]
        );
        assert!(
            page.messages
                .iter()
                .all(|message| message.text != "current")
        );
        assert!(!result.content.contains("must not appear"));
        assert_eq!(result.source_envelopes.len(), 2);
    }

    #[test]
    fn rejects_unknown_cursor_and_oversized_single_page() {
        let conversation = vec![labeled("u1", ChatRole::User, &"x".repeat(40_000))];
        let unknown = ToolCall {
            id: "history".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"before_message_id":"missing"}"#.into(),
        };
        assert!(load_history_page(&unknown, &conversation, None, 0).is_err());
        let current = labeled("u2", ChatRole::User, "current");
        let oversized = [conversation[0].clone(), current];
        let first = ToolCall {
            id: "history".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":1}"#.into(),
        };
        assert!(load_history_page(&first, &oversized, None, 0).is_err());
    }

    #[test]
    fn explicit_page_bytes_bound_framed_history_and_preserve_the_anchor() {
        let messages = (1..=8)
            .map(|i| labeled(&format!("m{i}"), ChatRole::User, &"查阅日程".repeat(45)))
            .collect::<Vec<_>>();
        let load = |args: serde_json::Value, budget: Option<usize>| {
            let call = ToolCall {
                id: "recall".into(),
                name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
                arguments_json: args.to_string(),
            };
            let ctx = HistoryLoadContext {
                call_id: &call.id,
                max_response_bytes: budget,
                ..Default::default()
            };
            load_history_page_bounded(&call, &messages, None, Some("m8"), &ctx, 0)
        };
        let args = json!({"around_message_id":"m4","limit":8,"include_tool_results":true,"max_bytes":8192});
        let result = load(args.clone(), None).unwrap();
        let paged = load(json!({"max_bytes":1500,"around_message_id":"m4","include_tool_results":true,"limit":8}),None).unwrap();
        assert!(result.content.len() > paged.content.len());
        assert_eq!(load(args, Some(1500)).unwrap().content, paged.content);
        assert!(
            crate::ai_agent::history::serialized_tool_response_bytes(
                "recall",
                &paged.content,
                None
            )
            .unwrap()
                <= 1500
        );
        let page: HistoryPage = serde_json::from_str(&paged.content).unwrap();
        assert!(page.messages.iter().any(|m| m.message_id == "m4"));
        assert!(page.has_more);
        let before = page.next_before_message_id.unwrap();
        let previous = load(json!({"before_message_id":before,"max_bytes":1500}), None).unwrap();
        let previous: HistoryPage = serde_json::from_str(&previous.content).unwrap();
        assert!(previous.messages.iter().all(|m| m.message_id < before));
        for value in [
            json!(null),
            json!(-1),
            json!("8192"),
            json!(0),
            json!(8193),
            json!(32768),
        ] {
            assert!(load(json!({"max_bytes":value}), None).is_err());
        }
        assert!(
            load(json!({"max_bytes":1}), None)
                .err()
                .unwrap()
                .message
                .contains("byte limit")
        );
    }

    #[test]
    fn around_message_id_windows_covered_history_and_rejects_post_checkpoint_and_mutex() {
        let mut conversation = (1..=16)
            .map(|i| {
                let role = if i % 2 == 1 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                };
                labeled(&format!("m{i}"), role, &format!("turn {i}"))
            })
            .collect::<Vec<_>>();
        // Insert a post-checkpoint turn m17 after covered_through = m14.
        conversation.push(labeled("m17", ChatRole::User, "after checkpoint"));

        // Default limit = 12 when omitted, bounded by covered_through = m14.
        let default_call = ToolCall {
            id: "h-default".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: "{}".into(),
        };
        let default_ctx = HistoryLoadContext {
            call_id: &default_call.id,
            ..Default::default()
        };
        let default_res = load_history_page_bounded(
            &default_call,
            &conversation,
            None,
            Some("m14"),
            &default_ctx,
            0,
        )
        .unwrap();
        let default_page: HistoryPage = serde_json::from_str(&default_res.content).unwrap();
        assert_eq!(default_page.messages.len(), 12);
        assert_eq!(default_page.messages[0].message_id, "m3");
        assert_eq!(default_page.messages[11].message_id, "m14");
        assert!(default_page.has_more);

        // around_message_id centers a 4-message window around m4 within covered m1..=m8.
        let around_call = ToolCall {
            id: "h-around".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"around_message_id":"m4","limit":4}"#.into(),
        };
        let around_ctx = HistoryLoadContext {
            call_id: &around_call.id,
            ..Default::default()
        };
        let around_res = load_history_page_bounded(
            &around_call,
            &conversation,
            None,
            Some("m8"),
            &around_ctx,
            0,
        )
        .unwrap();
        let around_page: HistoryPage = serde_json::from_str(&around_res.content).unwrap();
        let ids: Vec<&str> = around_page
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, vec!["m2", "m3", "m4", "m5"]);
        assert!(around_page.has_more);

        // Mutual exclusion between before_message_id and around_message_id.
        let mutex_call = ToolCall {
            id: "h-mutex".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"before_message_id":"m4","around_message_id":"m4"}"#.into(),
        };
        let mutex_ctx = HistoryLoadContext {
            call_id: &mutex_call.id,
            ..Default::default()
        };
        assert!(
            load_history_page_bounded(&mutex_call, &conversation, None, Some("m8"), &mutex_ctx, 0)
                .is_err()
        );

        // Reject message after covered_through with "already in your context".
        for args in [
            r#"{"before_message_id":"m9"}"#,
            r#"{"around_message_id":"m11"}"#,
        ] {
            let check_call = ToolCall {
                id: "h-new".into(),
                name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
                arguments_json: args.into(),
            };
            let check_ctx = HistoryLoadContext {
                call_id: &check_call.id,
                ..Default::default()
            };
            let err = load_history_page_bounded(
                &check_call,
                &conversation,
                None,
                Some("m8"),
                &check_ctx,
                0,
            )
            .unwrap_err();
            assert!(
                err.message.contains("already in your context"),
                "unexpected error: {}",
                err.message
            );
        }
    }

    #[test]
    fn include_tool_results_returns_authorized_calls_results_and_standalone_events() {
        let dest = DestinationIdentity::Model {
            connection_id: "gateway".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let mut user = labeled("u1", ChatRole::User, "run check");
        user.data_envelope.as_mut().unwrap().allowed_destinations = vec![dest.clone()];

        let registry = crate::ai_agent::ai_agent_provider_registry();
        let policy = ModelEgressPolicy {
            destination: dest.clone(),
            selected_source_tools: std::collections::BTreeSet::new(),
            export_authorization_id: "hist-export".into(),
            now_unix_ms: 10_000,
            byte_cap: 100_000,
            permission_resume: false,
        };
        let mut assistant = ChatMessage::agent_tool_calls(
            "a1",
            "checking now",
            vec![crate::chat::ToolCallRef {
                id: "c1".into(),
                name: "command_run".into(),
                arguments_json: r#"{"command":"uptime"}"#.into(),
            }],
        );
        let turn_a1 = crate::chat::ModelTurn {
            text: assistant.text.clone(),
            tool_calls: assistant
                .tool_calls
                .iter()
                .map(|c| ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments_json: c.arguments_json.clone(),
                })
                .collect(),
            stop_reason: crate::chat::StopReason::ToolUse,
            usage: Default::default(),
            provider_meta: Default::default(),
        };
        assistant.data_envelope = Some(
            policy
                .derive_model_output_envelope(
                    &turn_a1,
                    std::slice::from_ref(user.data_envelope.as_ref().unwrap()),
                )
                .unwrap(),
        );
        assistant.reasoning = Some("secret internal reasoning".into());

        // Tool result c1 issued by current-gateway assistant (empty allowed_destinations, exported via issuing_call_label).
        let mut t1 = ChatMessage::tool_result("t1", "c1", "load average: 0.42");
        t1.tool_ok = Some(true);
        t1.data_envelope = Some(
            crate::model_message_labels::read_result_envelope(
                &registry,
                &ToolCall {
                    id: "c1".into(),
                    name: "command_run".into(),
                    arguments_json: r#"{"command":"uptime"}"#.into(),
                },
                &crate::seam::ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: crate::seam::ToolOutputFormat::Text,
                    content: t1.text.clone(),
                    image_data_url: None,
                    document_preview: None,
                },
                crate::model_message_labels::ReadResultLabel {
                    envelope_id: "env-t1".into(),
                    observation_id: "obs-t1".into(),
                    source_object_id: None,
                    observed_at_unix_ms: 10_000,
                },
            )
            .unwrap(),
        );

        // Cross-gateway assistant + tool result c2 must be filtered as unavailable.
        let other_dest = DestinationIdentity::Model {
            connection_id: "other-gw".into(),
            connection_revision: 1,
            model_id: "other-model".into(),
            profile_revision: 1,
        };
        let mut other_assistant = ChatMessage::agent_tool_calls(
            "a-other",
            "other",
            vec![crate::chat::ToolCallRef {
                id: "c2".into(),
                name: "command_run".into(),
                arguments_json: r#"{"command":"whoami"}"#.into(),
            }],
        );
        other_assistant.data_envelope = crate::model_message_labels::model_bound_user_message(
            "a-other".into(),
            "other".into(),
            other_dest,
        )
        .unwrap()
        .data_envelope;
        let mut t2 = ChatMessage::tool_result("t2", "c2", "cross gateway tool secret");
        t2.tool_ok = Some(true);
        t2.data_envelope = Some(
            crate::model_message_labels::read_result_envelope(
                &registry,
                &ToolCall {
                    id: "c2".into(),
                    name: "command_run".into(),
                    arguments_json: r#"{"command":"whoami"}"#.into(),
                },
                &crate::seam::ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: crate::seam::ToolOutputFormat::Text,
                    content: t2.text.clone(),
                    image_data_url: None,
                    document_preview: None,
                },
                crate::model_message_labels::ReadResultLabel {
                    envelope_id: "env-t2".into(),
                    observation_id: "obs-t2".into(),
                    source_object_id: None,
                    observed_at_unix_ms: 10_000,
                },
            )
            .unwrap(),
        );

        let sub_evt = labeled(
            "evt-sub-1",
            ChatRole::SystemEvent,
            "subagent completed task X",
        );

        let conv = vec![
            user.clone(),
            assistant,
            t1,
            other_assistant,
            t2,
            sub_evt,
            labeled("u-now", ChatRole::User, "current"),
        ];

        // include_tool_results=false omits Tool messages & tool_calls, while preserving standalone SystemEvent.
        let call_plain = ToolCall {
            id: "h-plain".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":10}"#.into(),
        };
        let res_plain = load_history_page(&call_plain, &conv, Some(&policy), 10_000).unwrap();
        let page_plain: HistoryPage = serde_json::from_str(&res_plain.content).unwrap();
        assert!(page_plain.messages.iter().all(|m| m.role != "tool"));
        assert!(page_plain.messages.iter().all(|m| m.tool_calls.is_empty()));
        assert!(
            page_plain
                .messages
                .iter()
                .any(|m| m.message_id == "evt-sub-1")
        );
        assert!(!res_plain.content.contains("load average"));

        // include_tool_results=true includes authorized tool_calls & t1 with non-empty exported envelope, omits t2.
        let call_full = ToolCall {
            id: "h-full".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":10,"include_tool_results":true}"#.into(),
        };
        let res_full = load_history_page(&call_full, &conv, Some(&policy), 10_000).unwrap();
        let page_full: HistoryPage = serde_json::from_str(&res_full.content).unwrap();
        assert_eq!(page_full.unavailable_count, 2); // a-other and t2
        assert!(!res_full.content.contains("cross gateway tool secret"));
        assert!(!res_full.content.contains("secret internal reasoning"));
        let a1_proj = page_full
            .messages
            .iter()
            .find(|m| m.message_id == "a1")
            .unwrap();
        assert_eq!(a1_proj.tool_calls.len(), 1);
        let t1_proj = page_full
            .messages
            .iter()
            .find(|m| m.message_id == "t1")
            .unwrap();
        assert_eq!(t1_proj.tool_name.as_deref(), Some("command_run"));
        assert_eq!(t1_proj.tool_ok, Some(true));
        let wrapped =
            crate::model_message_labels::conversation_history_result_envelope_from_envelopes(
                user.data_envelope.as_ref(),
                &res_full.source_envelopes,
                "h-full",
                &res_full.content,
            )
            .unwrap()
            .unwrap();
        assert_eq!(wrapped.allowed_destinations, vec![dest]);
    }

    #[test]
    fn screenshots_strip_image_and_data_reads_return_fixed_placeholder() {
        let user = labeled("u1", ChatRole::User, "inspect");
        let dest = user.data_envelope.as_ref().unwrap().allowed_destinations[0].clone();
        let policy = ModelEgressPolicy {
            destination: dest,
            selected_source_tools: std::collections::BTreeSet::new(),
            export_authorization_id: "img-data".into(),
            now_unix_ms: 10_000,
            byte_cap: 100_000,
            permission_resume: false,
        };
        let mut assistant = ChatMessage::agent_tool_calls(
            "a1",
            "",
            vec![
                crate::chat::ToolCallRef {
                    id: "c-screen".into(),
                    name: crate::tool_names::DESKTOP_CAPTURE_SCREEN.into(),
                    arguments_json: "{}".into(),
                },
                crate::chat::ToolCallRef {
                    id: "c-data".into(),
                    name: crate::tool_names::CONVERSATION_READ.into(),
                    arguments_json: r#"{"conversation_id":"conv-1"}"#.into(),
                },
            ],
        );
        let turn_media = crate::chat::ModelTurn {
            text: assistant.text.clone(),
            tool_calls: assistant
                .tool_calls
                .iter()
                .map(|c| ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments_json: c.arguments_json.clone(),
                })
                .collect(),
            stop_reason: crate::chat::StopReason::ToolUse,
            usage: Default::default(),
            provider_meta: Default::default(),
        };
        assistant.data_envelope = Some(
            policy
                .derive_model_output_envelope(
                    &turn_media,
                    std::slice::from_ref(user.data_envelope.as_ref().unwrap()),
                )
                .unwrap(),
        );

        let registry = crate::ai_agent::ai_agent_provider_registry();
        let mut screen =
            ChatMessage::tool_result("t-screen", "c-screen", r#"{"width":1920,"height":1080}"#);
        screen.tool_ok = Some(true);
        screen.set_image(Some(
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==".into(),
        ));
        screen.data_envelope = Some(
            crate::model_message_labels::read_result_envelope(
                &registry,
                &ToolCall {
                    id: "c-screen".into(),
                    name: crate::tool_names::DESKTOP_CAPTURE_SCREEN.into(),
                    arguments_json: "{}".into(),
                },
                &crate::seam::ToolRunOutput {
                    ui_retirements: vec![],
                    directory_registration: false,
                    authorization: None,
                    format: crate::seam::ToolOutputFormat::Text,
                    content: screen.text.clone(),
                    image_data_url: screen.image_data_urls.first().cloned(),
                    document_preview: None,
                },
                crate::model_message_labels::ReadResultLabel {
                    envelope_id: "env-screen".into(),
                    observation_id: "obs-screen".into(),
                    source_object_id: None,
                    observed_at_unix_ms: 10_000,
                },
            )
            .unwrap(),
        );
        screen.data_envelope.as_mut().unwrap().sensitivity =
            desk_agent_protocol::data_lineage::Sensitivity::Sensitive;

        let mut data_res = ChatMessage::tool_result("t-data", "c-data", "secret memory body 999");
        data_res.tool_ok = Some(true);
        let mut data_env = labeled("t-data", ChatRole::Tool, "secret memory body 999")
            .data_envelope
            .unwrap();
        data_env.provenance.source_provider_id = "agent-data-source".into();
        data_env.provenance.source_tool_name = crate::tool_names::CONVERSATION_READ.into();
        data_res.data_envelope = Some(data_env);

        let conv = vec![
            user,
            assistant,
            screen,
            data_res,
            labeled("u-now", ChatRole::User, "next"),
        ];
        let call = ToolCall {
            id: "h-media".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":10,"include_tool_results":true}"#.into(),
        };
        let res = load_history_page(&call, &conv, Some(&policy), 10_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&res.content).unwrap();
        assert_eq!(page.unavailable_count, 0);
        let screen_proj = page
            .messages
            .iter()
            .find(|m| m.message_id == "t-screen")
            .unwrap();
        assert!(!res.content.contains("data:image/png"));
        assert!(screen_proj.text.contains("width"));
        let data_proj = page
            .messages
            .iter()
            .find(|m| m.message_id == "t-data")
            .unwrap();
        assert_eq!(data_proj.text, DATA_READ_PLACEHOLDER);
        assert!(!res.content.contains("secret memory body 999"));
        // Stale data-read envelope must not leak into exported source_envelopes.
        assert!(
            !res.source_envelopes
                .iter()
                .any(|e| { e.provenance.source_tool_name == crate::tool_names::CONVERSATION_READ })
        );
    }

    #[test]
    fn history_redacts_assistant_tool_calls_results_and_events_before_truncation() {
        let split_secret = "tok_secret_value_1234567890abcdef";
        let prefix = "p".repeat(4090);
        let mut assistant = labeled(
            "a1",
            ChatRole::Assistant,
            &format!("{prefix}{split_secret}"),
        );
        assistant.tool_calls = vec![crate::chat::ToolCallRef {
            id: "c1".into(),
            name: "command_run".into(),
            arguments_json: format!("{{\"cmd\":\"echo {prefix}{split_secret}\"}}"),
        }];
        let mut t1 = labeled("t1", ChatRole::Tool, &format!("{prefix}{split_secret}"));
        t1.tool_call_id = Some("c1".into());
        let evt = labeled(
            "e1",
            ChatRole::SystemEvent,
            &format!("notice {split_secret}"),
        );
        let untrusted = labeled(
            "u-ext",
            ChatRole::UntrustedOutput,
            &format!("ext {split_secret}"),
        );
        let conv = vec![
            assistant,
            t1,
            evt,
            untrusted,
            labeled("u2", ChatRole::User, "cur"),
        ];

        let known = crate::redaction::user_secrets::KnownSecrets::new([(
            String::from("abcdefghijklmnop"),
            split_secret.to_owned(),
        )]);
        let ctx = HistoryLoadContext {
            known_secrets: Some(&known),
            call_id: "h-redact",
            ..Default::default()
        };
        let call = ToolCall {
            id: "h-redact".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":10,"include_tool_results":true}"#.into(),
        };
        let res = load_history_page_bounded(&call, &conv, None, None, &ctx, 0).unwrap();
        assert!(
            !res.content.contains(split_secret) && !res.content.contains("1234567890abcdef"),
            "secret leaked across boundary: {}",
            res.content
        );
    }

    #[test]
    fn byte_packing_around_anchor_first_and_page_boundary_recomputes_approval_reasons() {
        // Generate a closed denial with owner evidence in a separate message.
        let mut owner = labeled("m1", ChatRole::User, &"evidence ".repeat(45));
        owner.data_envelope.as_mut().unwrap().envelope_id = "composed-owner-1".into();
        let owner_env = owner.data_envelope.clone().unwrap();
        let denial = crate::approval_review::action_denial_content(Some(
            crate::approval_review::ApprovalReasonCode::OwnerNotRequested,
        ));
        let mut denial_msg = ChatMessage::tool_result("m2", "call-1", denial.text().to_owned());
        denial_msg.data_envelope = crate::model_message_labels::composed_envelope(
            &denial,
            Some(&owner_env),
            "call-1",
            ServerResultSource::ExecutionStatus,
            false,
        )
        .unwrap();
        let tail = labeled("m3", ChatRole::Assistant, "closing note");
        let conv = vec![
            owner,
            denial_msg,
            tail,
            labeled("m4", ChatRole::User, "current"),
        ];

        // A page without the owner message still carries the closed reason code.
        let call_tight = ToolCall {
            id: "h-tight".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":10,"include_tool_results":true}"#.into(),
        };
        let ctx_tight = HistoryLoadContext {
            call_id: &call_tight.id,
            max_response_bytes: Some(1_150),
            ..Default::default()
        };
        let res_tight =
            load_history_page_bounded(&call_tight, &conv, None, None, &ctx_tight, 0).unwrap();
        let page_tight: HistoryPage = serde_json::from_str(&res_tight.content).unwrap();
        assert!(page_tight.messages.iter().all(|m| m.message_id != "m1"));
        assert!(page_tight.messages.iter().any(|m| m.message_id == "m2"));
        assert!(
            res_tight
                .content
                .contains("reason_code=owner_not_requested")
        );
        assert!(!res_tight.content.contains("Reviewer reason"));
        assert!(page_tight.has_more);
        assert_eq!(page_tight.next_before_message_id.as_deref(), Some("m2"));

        // 2) around_message_id="m2" with tight budget prioritizes keeping the anchor m2 first.
        let call_around = ToolCall {
            id: "h-around-anchor".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"around_message_id":"m2","limit":10,"include_tool_results":true}"#
                .into(),
        };
        let ctx_around = HistoryLoadContext {
            call_id: &call_around.id,
            max_response_bytes: Some(1_050),
            ..Default::default()
        };
        let res_around =
            load_history_page_bounded(&call_around, &conv, None, None, &ctx_around, 0).unwrap();
        let page_around: HistoryPage = serde_json::from_str(&res_around.content).unwrap();
        assert!(page_around.messages.iter().any(|m| m.message_id == "m2"));
    }

    #[test]
    fn recalled_system_event_msg_alias_projects_and_expands_for_around() {
        let mut refs = UiReferenceState::default();
        let evt = labeled(
            "evt-unregistered-subagent",
            ChatRole::SystemEvent,
            "child finished work",
        );
        let conv = vec![evt, labeled("u1", ChatRole::User, "later")];
        let call = ToolCall {
            id: "h-evt".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"limit":5}"#.into(),
        };
        let res = load_history_page(&call, &conv, None, 0).unwrap();
        let mut tool_msg = ChatMessage::tool_result("hist-page-1", &call.id, res.content);
        tool_msg.tool_ok = Some(true);
        tool_msg.data_envelope =
            crate::model_message_labels::conversation_history_result_envelope_from_envelopes(
                None,
                &res.source_envelopes,
                &call.id,
                &tool_msg.text,
            )
            .unwrap();

        refs.observe(&[tool_msg.clone()]).unwrap();
        let alias = refs
            .message_alias("evt-unregistered-subagent")
            .expect("history page observe must register SystemEvent alias")
            .to_owned();
        let mut projected = tool_msg;
        crate::ui_model_ids::project_model_message(
            &mut projected,
            Some(&refs),
            &[],
            ModelUseCase::Agent,
        );
        assert!(projected.text.contains(&alias));

        let next_call = ToolCall {
            id: "h-around-evt".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: serde_json::json!({ "around_message_id": alias }).to_string(),
        };
        let (expanded, _) = refs.expand_call(&next_call).unwrap();
        assert!(
            expanded
                .arguments_json
                .contains("evt-unregistered-subagent")
        );
    }

    #[test]
    fn empty_imageless_assistant_excluded_without_tool_results_and_remaining_calls_emitted() {
        let mut assistant_shell = ChatMessage::agent_tool_calls(
            "a-shell",
            "   ",
            vec![crate::chat::ToolCallRef {
                id: "tc-shell".into(),
                name: "command_run".into(),
                arguments_json: "{}".into(),
            }],
        );
        let u1 = labeled("u1", ChatRole::User, "hello");
        assistant_shell.data_envelope = u1.data_envelope.clone();
        let mut assistant_img = ChatMessage::text("a-img", ChatRole::Assistant, "")
            .with_image("data:image/png;base64,AAAA");
        let mut img_env = u1.data_envelope.clone().unwrap();
        let img_len = crate::model_egress::message_content_bytes(&assistant_img)
            .unwrap()
            .len() as u64;
        match &mut img_env.content {
            desk_agent_protocol::data_lineage::ContentRef::Message { size_bytes, .. }
            | desk_agent_protocol::data_lineage::ContentRef::ImmutableBlob { size_bytes, .. }
            | desk_agent_protocol::data_lineage::ContentRef::EphemeralObservation {
                size_bytes,
                ..
            } => {
                *size_bytes = img_len;
            }
            _ => {}
        }
        assistant_img.set_label(Some(img_env));
        let tool_msg = labeled("t1", ChatRole::Tool, "cmd out");
        let conv = vec![
            u1,
            assistant_shell,
            tool_msg,
            assistant_img,
            labeled("u-tail", ChatRole::User, "tail"),
        ];

        // 1) include_tool_results=false skips empty imageless assistant shell while keeping imaged one.
        let call_no_tools = ToolCall {
            id: "h-no-tools".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: "{}".into(),
        };
        let ctx_no_tools = HistoryLoadContext {
            call_id: &call_no_tools.id,
            remaining_calls: Some(11),
            ..Default::default()
        };
        let res_no_tools =
            load_history_page_bounded(&call_no_tools, &conv, None, None, &ctx_no_tools, 0).unwrap();
        let page_no_tools: HistoryPage = serde_json::from_str(&res_no_tools.content).unwrap();
        let ids: Vec<&str> = page_no_tools
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids, vec!["u1", "a-img"]);
        assert_eq!(page_no_tools.remaining_calls, Some(11));

        // 2) include_tool_results=true retains both the assistant tool call shell and tool result.
        let call_with_tools = ToolCall {
            id: "h-with-tools".into(),
            name: crate::tool_names::CONVERSATION_LOAD_HISTORY.into(),
            arguments_json: r#"{"include_tool_results":true}"#.into(),
        };
        let ctx_with_tools = HistoryLoadContext {
            call_id: &call_with_tools.id,
            remaining_calls: Some(10),
            ..Default::default()
        };
        let res_with_tools =
            load_history_page_bounded(&call_with_tools, &conv, None, None, &ctx_with_tools, 0)
                .unwrap();
        let page_with_tools: HistoryPage = serde_json::from_str(&res_with_tools.content).unwrap();
        let ids_with: Vec<&str> = page_with_tools
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect();
        assert_eq!(ids_with, vec!["u1", "a-shell", "t1", "a-img"]);
        assert_eq!(page_with_tools.remaining_calls, Some(10));
    }
}
