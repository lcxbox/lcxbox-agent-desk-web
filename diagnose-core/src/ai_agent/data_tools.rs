//! Model-facing agent data tools; all authority is supplied by the host ports.

use crate::{
    chat::{ToolCall, ToolSpec},
    registry::{RegisteredTool, ToolEffect},
    session::{PersistedAgentSession, TriggerOrigin},
};
use desk_agent_protocol::{
    AgentError, AgentErrorKind,
    ai_agent::{
        history::{ConversationReadRequest, ConversationReadView, ConversationSearchRequest},
        memory::{
            MemoryForgetTarget, MemoryHistoryRequest, MemoryReadRequest, MemorySearchRequest,
            MemoryWriteRequest,
        },
        user_instructions::AgentDataSettings,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::chat::ChatMessage;
use crate::ui_references::UiReferenceState;

use crate::tool_names::{
    CONVERSATION_READ, CONVERSATION_SEARCH, MEMORY_MANAGE, MEMORY_READ, MEMORY_SEARCH,
};

fn tool(name: &str, description: &str, schema: Value, effect: ToolEffect) -> RegisteredTool {
    RegisteredTool {
        spec: ToolSpec {
            name: name.into(),
            description: description.into(),
            parameters_schema: schema,
        },
        required_device_capability: None,
        effect,
    }
}

fn queries(limits: &desk_agent_protocol::ai_agent::limits::AgentRetrievalLimits) -> Value {
    json!({"type":"array","minItems":1,"maxItems":limits.query_groups,"items":{"type":"string","minLength":1,"maxLength":limits.query_chars}})
}
fn scope() -> Value {
    json!({"type":"string","enum":["current_device","all_my_devices"],"default":"current_device"})
}

pub fn memory_registry(
    limits: &desk_agent_protocol::ai_agent::limits::AgentDataLimits,
) -> Vec<RegisteredTool> {
    let manage_schema = json!({
        "type": "object",
        "required": ["operation"],
        "additionalProperties": false,
        "x-maxCombinedUtf8Bytes": {"fields": ["content", "context"], "maximum": limits.memory.draft_bytes},
        "examples": [{"operation": "remember", "summary": "<short unique line>", "content": "<value>"}],
        "properties": {
            "operation": {"type": "string", "enum": ["remember", "update", "forget"]},
            "kind": {"type": "string", "enum": ["fact"], "default": "fact"},
            "summary": {"type": "string", "minLength": 1, "maxLength": limits.memory.summary_bytes, "description": "Required single-line unique summary within the same scope (no newlines)."},
            "content": {"type": "string", "minLength": 1, "maxLength": limits.memory.draft_bytes},
            "context": {"type": "string", "maxLength": limits.memory.draft_bytes},
            "scope": {"type": "string", "enum": ["personal", "current_device"], "default": "personal"},
            "target_ref": {"type": "string", "minLength": 1, "maxLength": 256, "description": "For current_device scope, use the target_ref from this request's selected devices. Required when several devices are selected."},
            "source_refs": {"type": "array", "maxItems": limits.memory.source_refs.saturating_sub(1), "items": {
                "type": "object", "required": ["kind", "id", "role"], "additionalProperties": false, "properties": {
                    "kind": {"type": "string", "enum": ["input", "agent_message", "receipt", "native_status", "previous_memory"]},
                    "id": {"type": "string", "minLength": 1, "maxLength": 256},
                    "revision": {"type": "integer", "minimum": 1},
                    "role": {"type": "string", "enum": ["background", "evidence", "previous_memory"]}
                }
            }},
            "memory_id": {"type": "string", "minLength": 4, "maxLength": 16, "pattern": "^mem[1-9][0-9]{0,12}$"},
            "expected_revision": {"type": "integer", "minimum": 1}
        },
        "allOf": [
            {
                "if": {"required": ["operation"], "properties": {"operation": {"const": "remember"}}},
                "then": {
                    "required": ["summary", "content"],
                    "not": {"anyOf": [{"required": ["memory_id"]}, {"required": ["expected_revision"]}]}
                }
            },
            {
                "if": {"required": ["operation"], "properties": {"operation": {"const": "update"}}},
                "then": {"required": ["memory_id", "expected_revision", "summary", "content"]}
            },
            {
                "if": {"required": ["operation"], "properties": {"operation": {"const": "forget"}}},
                "then": {
                    "required": ["memory_id", "expected_revision"],
                    "not": {"anyOf": [
                        {"required": ["summary"]},
                        {"required": ["content"]},
                        {"required": ["context"]},
                        {"required": ["kind"]},
                        {"required": ["scope"]},
                        {"required": ["target_ref"]},
                        {"required": ["source_refs"]}
                    ]}
                }
            }
        ]
    });
    vec![
        tool(
            MEMORY_READ,
            "Read personal/device memory data. Select target: \"current\" batch-reads full content, context, revision, timestamps and source_ids for memory_ids from the injected summary catalog or memory_search (check missing_ids and omitted_ids; required before updating or forgetting); \"history\" reads retained revisions of one memory_id newest first (recorded_at_unix_ms is platform recording time; keep historical and pending_conflict values distinct from current preferences); \"source\" reads independent evidence for a source_id returned by memory_read or memory_search (history search source_ids belong to conversation_read). When the owner asks for the original source, cite it as 〔来源:source_id〕. Read-only; grants no write or execution authority.",
            json!({
                "type": "object",
                "required": ["target"],
                "additionalProperties": false,
                "examples": [{"target": "current", "memory_ids": ["mem1"]}],
                "properties": {
                    "target": {"type": "string", "enum": ["current", "history", "source"]},
                    "memory_ids": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": limits.memory.read_batch,
                        "items": {"type": "string", "minLength": 4, "maxLength": 16, "pattern": "^mem[1-9][0-9]{0,12}$"}
                    },
                    "memory_id": {"type": "string", "minLength": 4, "maxLength": 16, "pattern": "^mem[1-9][0-9]{0,12}$"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": limits.retrieval.read_messages, "default": limits.retrieval.read_messages},
                    "cursor": {"type": "string", "maxLength": 128},
                    "source_id": {"type": "string", "minLength": 1, "maxLength": 256},
                    "max_bytes": {"type": "integer", "minimum": 4, "maximum": limits.retrieval.episode.response_bytes, "default": limits.retrieval.episode.response_bytes}
                },
                "allOf": [
                    {
                        "if": {"properties": {"target": {"const": "current"}}},
                        "then": {
                            "required": ["memory_ids"],
                            "not": {"anyOf": [
                                {"required": ["memory_id"]},
                                {"required": ["limit"]},
                                {"required": ["cursor"]},
                                {"required": ["source_id"]},
                                {"required": ["max_bytes"]}
                            ]}
                        }
                    },
                    {
                        "if": {"properties": {"target": {"const": "history"}}},
                        "then": {
                            "required": ["memory_id"],
                            "not": {"anyOf": [
                                {"required": ["memory_ids"]},
                                {"required": ["source_id"]},
                                {"required": ["max_bytes"]}
                            ]}
                        }
                    },
                    {
                        "if": {"properties": {"target": {"const": "source"}}},
                        "then": {
                            "required": ["source_id"],
                            "not": {"anyOf": [
                                {"required": ["memory_ids"]},
                                {"required": ["memory_id"]},
                                {"required": ["limit"]},
                                {"required": ["cursor"]}
                            ]}
                        }
                    }
                ]
            }),
            ToolEffect::MemoryQuery,
        ),
        tool(
            MEMORY_SEARCH,
            "Search current stable personal/device facts (including account facts within authorized device scope), especially unlisted memories when the injected summary catalog has has_more=true or to read full matches directly. Group synonyms/bilingual terms within each keyword group; further searches use remaining retrieval budget. For prior versions use memory_read(target=\"history\"); for past activities/research use conversation_search. Results include versions/sources, not action authority. Cite a returned source as 〔来源:source_id〕 only when the owner asks where a memory came from.",
            json!({"type":"object","properties":{"queries":queries(&limits.retrieval),
                "scope":scope(),"limit":{"type":"integer","minimum":1,"maximum":limits.retrieval.relevance_hits,"default":5_u32.min(limits.retrieval.relevance_hits)},"cursor":{"type":"string","maxLength":128}},
                "required":["queries","limit"],"additionalProperties":false}),
            ToolEffect::MemoryQuery,
        ),
        tool(
            MEMORY_MANAGE,
            "You decide which stable facts to retain and how they relate to existing memories. Check current summary catalog first; read the full body via memory_read(target=\"current\") (or memory_search) before updating or forgetting an observed memory_id and expected_revision, preserving still-valid information in complete replacement content. Remember and update require a unique single-line summary within the same scope (no newlines), self-contained content and useful context. The platform stores your exact draft after deterministic source, permission, version and quota checks; no second model rewrites or reviews it. The platform binds the actual current owner input automatically; optional source_refs add observed evidence or background. Distinguish owner assertions from questions, quotes, drafts, guesses and one-off activities. Ask for clarification when necessary. Remember/update must be the only tool in the model response. Applied means committed; skipped/rejected/conflict does not confirm a write. content_retention_denied comes from the data in this conversation, never from the wording or topic of the draft: do not reword or retry it. When the fact came from the owner, cite only their input in source_refs; otherwise tell the owner it could not be saved. Continue your answer using the actual tool result. Forget requires an explicit owner request and a read observed target revision; every call in that batch must be forget. Never persist credentials.",
            manage_schema,
            ToolEffect::MemoryWrite,
        ),
    ]
}

pub fn conversation_registry(
    limits: &desk_agent_protocol::ai_agent::limits::AgentDataLimits,
) -> Vec<RegisteredTool> {
    vec![
        tool(
            CONVERSATION_SEARCH,
            "Find other personal AI agent conversations, visible original text and verified native receipts within this task's authorized scope. Submit short keyword groups (OR within each group), using synonyms or bilingual variants. Default is current_device; choose all_my_devices for an authorized cross-device review when the owner did not limit the device. Exclude the current root by default. sort=time enumerates an explicit time range or specified conversations without relevance top-k and may omit queries; order=desc is newest first, order=asc is oldest first. recorded_at is recording time; native_action_at requires native evidence and may only have an uncertain interval. Results may be partial; no hit never proves an action never happened. Native status summaries are historical state-machine observations, not business success. no_native_task only describes the complete native inventory; it does not mean there is no unfinished business. Read a summary source_id when has_more is true, and check context and later outcomes before deciding completion. Cite observed sources as 〔来源:source_id〕.",
            json!({"type":"object","required":["limit"],"properties":{
                "queries":queries(&limits.retrieval),"scope":scope(),"conversation_ids":{"description":"Use conversation_id aliases from prior results, such as cv1.","type":"array","maxItems":limits.retrieval.max_search_conversations,"items":{"type":"string","minLength":1,"maxLength":256}},
                "time_range":{"type":"object","x-maxSpanDays":limits.retrieval.search_window_days,"required":["from_unix_ms","until_unix_ms"],"additionalProperties":false,"properties":{
                    "from_unix_ms":{"type":"integer","minimum":0},"until_unix_ms":{"type":"integer","minimum":1}}},
                "time_field":{"type":"string","enum":["recorded_at","native_action_at"],"default":"recorded_at"},
                "source_kinds":{"type":"array","maxItems":4,"items":{"type":"string","enum":["input","agent_message","receipt","native_status"]}},
                "exclude_current_conversation":{"type":"boolean","default":true},"sort":{"type":"string","enum":["relevance","time"],"default":"relevance"},
                "order":{"type":"string","enum":["asc","desc"],"default":"desc"},
                "limit":{"type":"integer","minimum":1,"maximum":limits.retrieval.time_hits.max(limits.retrieval.relevance_hits),"default":5_u32.min(limits.retrieval.time_hits).min(limits.retrieval.relevance_hits)},"cursor":{"type":"string","maxLength":128}},
                "allOf":[{"if":{"required":["sort"],"properties":{"sort":{"const":"time"}}},
                    "then":{"properties":{"limit":{"maximum":limits.retrieval.time_hits}}},
                    "else":{"properties":{"limit":{"maximum":limits.retrieval.relevance_hits}}}}],
                "anyOf":[{"required":["queries"]},{"required":["sort","time_range"],"properties":{"sort":{"const":"time"}}},{"required":["sort","conversation_ids"],"properties":{"sort":{"const":"time"},"conversation_ids":{"minItems":1}}}],"additionalProperties":false}),
            ToolEffect::AgentHistory,
        ),
        tool(
            CONVERSATION_READ,
            "Read an authorized source from a previous search: view=context loads its original nearby text, view=latest checks that conversation's newest permitted tail. Read related native results to distinguish drafts, failures, unknown outcomes and verified completion. Native states are historical and labeled with their actual observation time; a completed native task alone does not establish business success. Old permission or handles never authorize execution. Return partial when coverage or limits are incomplete. Only source_id and issued cursors are accepted; do not construct arbitrary conversation locators.",
            json!({"type":"object","required":["source_id"],"properties":{"source_id":{"type":"string","minLength":1,"maxLength":256},
                "view":{"type":"string","enum":["context","latest"],"default":"context"},"limit":{"type":"integer","minimum":1,"maximum":limits.retrieval.read_messages,"default":10_u32.min(limits.retrieval.read_messages)},
                "max_bytes":{"type":"integer","minimum":4,"maximum":limits.retrieval.episode.response_bytes,"default":limits.retrieval.episode.response_bytes},"cursor":{"type":"string","maxLength":128}},"additionalProperties":false}),
            ToolEffect::AgentHistory,
        ),
    ]
}

pub fn for_session(
    session: &PersistedAgentSession,
    settings: &AgentDataSettings,
    memory_port: bool,
    mutation_port: bool,
    history_port: bool,
    now_unix_ms: u64,
) -> Vec<RegisteredTool> {
    let mut tools = Vec::new();
    if !super::data_access::eligible_origin(session) {
        return tools;
    }
    if memory_port
        && settings.automatic_memory_enabled
        && super::memory_access::usable_memory_scope(session, now_unix_ms).is_some()
    {
        tools.extend(
            memory_registry(
                &session
                    .agent_data
                    .as_ref()
                    .expect("eligible agent data")
                    .limits,
            )
            .into_iter()
            .filter(|tool| tool.name() != MEMORY_MANAGE || mutation_port),
        );
    }
    if history_port
        && settings.model_history_search_enabled
        && super::data_access::usable_history_scope(session, now_unix_ms).is_some()
    {
        tools.extend(conversation_registry(
            &session
                .agent_data
                .as_ref()
                .expect("eligible agent data")
                .limits,
        ));
    }
    if session.trigger_origin != TriggerOrigin::User {
        for tool in &mut tools {
            if tool.name() == MEMORY_MANAGE {
                if let Some(allowed) = tool
                    .spec
                    .parameters_schema
                    .pointer_mut("/properties/operation/enum")
                    .and_then(Value::as_array_mut)
                {
                    allowed.retain(|value| value != "forget");
                }
                if let Some(clauses) = tool
                    .spec
                    .parameters_schema
                    .get_mut("allOf")
                    .and_then(Value::as_array_mut)
                {
                    clauses.retain(|clause| {
                        clause["if"]["properties"]["operation"]["const"] != "forget"
                    });
                }
            }
        }
    }
    if let Some(tool) = tools.iter_mut().find(|tool| tool.name() == MEMORY_MANAGE)
        && let Some(max_refs) = owner_input_source_ref_limit(session)
    {
        tool.spec.description.push_str(
            "\nLatest native owner input source_ref: {\"kind\":\"input\",\"id\":\"input:0\",\"role\":\"evidence\"}. Use it only for that owner's explicit assertion; a locator grants no permission.",
        );
        if max_refs > 1 {
            let max_ago = max_refs - 1;
            tool.spec.description.push_str(&format!(
                "\nWhen earlier native owner inputs are present in this model context, cite \"input:1\"..\"input:{max_ago}\" (\"input:1\" is immediately before \"input:0\") with role \"background\" and combine only the relevant fact with its follow-up confirmation.",
            ));
        }
    }
    tools
}

fn owner_input_source_ref_limit(session: &PersistedAgentSession) -> Option<usize> {
    let data = session.agent_data.as_deref()?;
    let scope = data.memory_access_scope.as_deref()?;
    if scope.authorized_input_seq != data.current_actor_input_seq {
        return None;
    }
    let limit = data.limits.memory.source_refs as usize;
    if limit == 0 || owner_inputs(&session.conversation).next().is_none() {
        return None;
    }
    Some(limit)
}

/// Prefix of the reserved owner input source reference `input:<owner_inputs_ago>`.
pub const OWNER_INPUT_REF_PREFIX: &str = "input:";

/// Native owner inputs, newest first. Runtime bridges may also have the user
/// role; locators only identify native owner inputs and the host verifies
/// actual producer visibility and authority.
fn owner_inputs(conversation: &[ChatMessage]) -> impl Iterator<Item = &ChatMessage> {
    conversation.iter().rev().filter(|message| {
        message.role == crate::chat::ChatRole::User
            && message.data_envelope.as_ref().is_some_and(|envelope| {
                envelope.provenance.source_provider_id == "ai-agent-user"
                    && envelope.provenance.source_tool_name
                        == crate::model_message_labels::sources::USER_MESSAGE
                    && envelope.provenance.source_object_id.as_deref()
                        == Some(message.message_id.as_str())
            })
    })
}

/// Resolves a reserved `input:<n>` source reference made by the model that
/// produced `producer_message_id`. Counting starts at the inputs before that
/// message, so inputs queued after the request was projected do not shift it.
/// Returns `None` for any other reference or an unknown input.
pub fn owner_input_message<'a>(
    session: &'a PersistedAgentSession,
    producer_message_id: &str,
    reference: &str,
) -> Option<&'a ChatMessage> {
    let ago = reference
        .strip_prefix(OWNER_INPUT_REF_PREFIX)
        .filter(|digits| digits == &"0" || !digits.starts_with('0'))?
        .parse::<usize>()
        .ok()?;
    let producer = session
        .conversation
        .iter()
        .position(|message| message.message_id == producer_message_id)?;
    owner_inputs(&session.conversation[..producer]).nth(ago)
}

pub fn is_data_effect(effect: ToolEffect) -> bool {
    matches!(
        effect,
        ToolEffect::MemoryQuery | ToolEffect::MemoryWrite | ToolEffect::AgentHistory
    )
}

/// This session gate is used by both tool advertisement and final lookup.
pub fn session_allows(tool: &RegisteredTool, session: &PersistedAgentSession) -> bool {
    if !is_data_effect(tool.effect) {
        return !is_data_tool(tool.name());
    }
    if !super::data_access::eligible_origin(session) || tool.required_device_capability.is_some() {
        return false;
    }
    match tool.name() {
        MEMORY_READ | MEMORY_SEARCH => {
            tool.effect == ToolEffect::MemoryQuery
                && super::memory_access::usable_memory_scope(session, 0).is_some()
        }
        MEMORY_MANAGE => {
            tool.effect == ToolEffect::MemoryWrite
                && super::memory_access::usable_memory_scope(session, 0).is_some()
        }
        CONVERSATION_SEARCH | CONVERSATION_READ => {
            tool.effect == ToolEffect::AgentHistory
                && super::data_access::usable_history_scope(session, 0).is_some()
        }
        _ => false,
    }
}

pub enum ParsedDataCall {
    ReadMemories(MemoryReadRequest),
    SearchMemories(MemorySearchRequest),
    ReadMemoryHistory(MemoryHistoryRequest),
    ManageMemory(MemoryWriteRequest),
    SearchConversations(ConversationSearchRequest),
    ReadConversation(ConversationReadRequest),
    ReadMemorySource { source_id: String, max_bytes: u32 },
}

// Resolve omitted limits from the frozen policy while retaining strict typed
// JSON decoding, including duplicate-field and explicit-null rejection.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowRead {
    source_id: String,
    #[serde(default)]
    view: ConversationReadView,
    #[serde(default, deserialize_with = "provided_u32")]
    limit: Option<u32>,
    #[serde(default, deserialize_with = "provided_u32")]
    max_bytes: Option<u32>,
    cursor: Option<String>,
}

fn provided_u32<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    u32::deserialize(deserializer).map(Some)
}

pub fn parse(call: &ToolCall) -> Result<ParsedDataCall, AgentError> {
    parse_impl(call, None, &UiReferenceState::default())
}

/// Parses a recorded model call. Admission has already bound the exact model
/// argument bytes; record aliases expand only in the parsed request.
pub fn parse_with_limits(
    call: &ToolCall,
    limits: &desk_agent_protocol::ai_agent::limits::AgentDataLimits,
    references: &UiReferenceState,
) -> Result<ParsedDataCall, AgentError> {
    parse_impl(call, Some(limits), references)
}

fn expand_memory_target(
    references: &UiReferenceState,
    request: &mut MemoryWriteRequest,
) -> Result<(), AgentError> {
    if let MemoryWriteRequest::Update { memory_id, .. }
    | MemoryWriteRequest::Forget { memory_id, .. } = request
    {
        *memory_id = references.expand_record_id("mem", memory_id)?;
    }
    Ok(())
}

// Missing/duplicate field names come from the target type. Other serde messages
// can contain caller values, so retain only the expected contract and location.
fn decode_error(error: serde_json::Error) -> AgentError {
    let message = error.to_string();
    let detail =
        if message.starts_with("missing field `") || message.starts_with("duplicate field `") {
            message
        } else if let Some((_, expected)) = message.rsplit_once(", expected ") {
            let kind = if message.starts_with("unknown field ") {
                "unknown field"
            } else if message.starts_with("unknown variant ") {
                "unknown variant"
            } else if message.starts_with("invalid type: ") {
                "invalid type"
            } else {
                "invalid argument value"
            };
            format!("{kind}; expected {expected}")
        } else {
            let kind = match error.classify() {
                serde_json::error::Category::Eof => "unexpected end of JSON",
                serde_json::error::Category::Syntax => "invalid JSON syntax",
                serde_json::error::Category::Data => "invalid argument structure",
                serde_json::error::Category::Io => "JSON input could not be read",
            };
            format!(
                "{kind} at line {} column {}; follow the parameter schema",
                error.line(),
                error.column()
            )
        };
    invalid(format!("Invalid agent data tool arguments: {detail}"))
}

fn parse_impl(
    call: &ToolCall,
    limits: Option<&desk_agent_protocol::ai_agent::limits::AgentDataLimits>,
    references: &UiReferenceState,
) -> Result<ParsedDataCall, AgentError> {
    let parsed = match call.name.as_str() {
        MEMORY_READ => {
            #[derive(Deserialize)]
            #[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
            enum MemoryReadTarget {
                Current {
                    memory_ids: Vec<String>,
                },
                History {
                    memory_id: String,
                    #[serde(default, deserialize_with = "provided_u32")]
                    limit: Option<u32>,
                    cursor: Option<String>,
                },
                Source {
                    source_id: String,
                    #[serde(default, deserialize_with = "provided_u32")]
                    max_bytes: Option<u32>,
                },
            }
            let target: MemoryReadTarget =
                serde_json::from_str(&call.arguments_json).map_err(decode_error)?;
            match target {
                MemoryReadTarget::Current { memory_ids } => {
                    let mut request = MemoryReadRequest { memory_ids };
                    if let Some(limits) = limits {
                        request
                            .validate_with_limits(&limits.memory)
                            .map_err(invalid)?;
                    } else {
                        request.validate().map_err(invalid)?;
                    }
                    for id in &mut request.memory_ids {
                        *id = references.expand_record_id("mem", id)?;
                    }
                    let mut seen = std::collections::BTreeSet::new();
                    request.memory_ids.retain(|id| seen.insert(id.clone()));
                    if let Some(limits) = limits {
                        request
                            .validate_with_limits(&limits.memory)
                            .map_err(invalid)?;
                    } else {
                        request.validate().map_err(invalid)?;
                    }
                    ParsedDataCall::ReadMemories(request)
                }
                MemoryReadTarget::History {
                    memory_id,
                    limit,
                    cursor,
                } => {
                    let defaults = Default::default();
                    let limits = limits.map_or(&defaults, |limits| &limits.retrieval);
                    let request = MemoryHistoryRequest {
                        memory_id: references.expand_record_id("mem", &memory_id)?,
                        limit: limit.unwrap_or(limits.read_messages),
                        cursor,
                    };
                    request.validate_with_limits(limits).map_err(invalid)?;
                    ParsedDataCall::ReadMemoryHistory(request)
                }
                MemoryReadTarget::Source {
                    source_id,
                    max_bytes,
                } => {
                    let maximum = limits.map_or_else(
                        || {
                            desk_agent_protocol::ai_agent::limits::RetrievalEpisodeLimits::default()
                                .response_bytes
                        },
                        |limits| limits.retrieval.episode.response_bytes,
                    );
                    let max_bytes = max_bytes.unwrap_or(maximum);
                    desk_agent_protocol::ai_agent::source::validate_source_id(&source_id)
                        .map_err(invalid)?;
                    if !(4..=maximum).contains(&max_bytes) {
                        return Err(invalid("Invalid source read limit"));
                    }
                    ParsedDataCall::ReadMemorySource {
                        source_id,
                        max_bytes,
                    }
                }
            }
        }
        MEMORY_SEARCH => {
            let request: MemorySearchRequest =
                serde_json::from_str(&call.arguments_json).map_err(decode_error)?;
            if let Some(limits) = limits {
                request.validate_with_limits(&limits.retrieval)
            } else {
                request.validate()
            }
            .map_err(invalid)?;
            ParsedDataCall::SearchMemories(request)
        }
        MEMORY_MANAGE => {
            let mut request: MemoryWriteRequest =
                serde_json::from_str(&call.arguments_json).map_err(decode_error)?;
            expand_memory_target(references, &mut request)?;
            if let Some(limits) = limits {
                request
                    .validate_with_limits(&limits.memory)
                    .map_err(invalid)?;
            } else {
                request.validate().map_err(invalid)?;
            }
            ParsedDataCall::ManageMemory(request)
        }
        CONVERSATION_SEARCH => {
            let request: ConversationSearchRequest =
                serde_json::from_str(&call.arguments_json).map_err(decode_error)?;
            if let Some(limits) = limits {
                request
                    .validate_with_limits(&limits.retrieval)
                    .map_err(invalid)?;
            } else {
                request.validate().map_err(invalid)?;
            }
            ParsedDataCall::SearchConversations(request)
        }
        CONVERSATION_READ => {
            let defaults = Default::default();
            let limits = limits.map_or(&defaults, |limits| &limits.retrieval);
            let input: WindowRead =
                serde_json::from_str(&call.arguments_json).map_err(decode_error)?;
            let request = ConversationReadRequest {
                source_id: input.source_id,
                view: input.view,
                limit: input
                    .limit
                    .unwrap_or_else(|| 10_u32.min(limits.read_messages)),
                max_bytes: input.max_bytes.unwrap_or(limits.episode.response_bytes),
                cursor: input.cursor,
            };
            request.validate_with_limits(limits).map_err(invalid)?;
            ParsedDataCall::ReadConversation(request)
        }
        _ => return Err(invalid("Unknown agent data tool")),
    };
    Ok(parsed)
}

pub(crate) fn prepare_memory_batch(
    calls: &[ToolCall],
    references: &UiReferenceState,
) -> Result<Option<Vec<MemoryForgetTarget>>, AgentError> {
    let targets = forget_batch(calls, references)?;
    if targets.is_none() && calls.len() != 1 && calls.iter().any(|call| call.name == MEMORY_MANAGE)
    {
        return Err(invalid(
            "Save or update memory as the only tool in its model response; complete other operations separately.",
        ));
    }
    Ok(targets)
}

/// `references` is the issuing session's alias table; forget targets are
/// returned with native memory ids.
pub fn forget_batch(
    calls: &[ToolCall],
    references: &UiReferenceState,
) -> Result<Option<Vec<MemoryForgetTarget>>, AgentError> {
    let proposals = calls
        .iter()
        .filter(|call| call.name == MEMORY_MANAGE)
        .map(|call| serde_json::from_str::<MemoryWriteRequest>(&call.arguments_json))
        .collect::<Vec<_>>();
    let requested = proposals
        .iter()
        .any(|request| matches!(request, Ok(MemoryWriteRequest::Forget { .. })))
        || proposals
            .iter()
            .zip(calls.iter().filter(|call| call.name == MEMORY_MANAGE))
            .any(|(request, call)| {
                request.is_err()
                    && serde_json::from_str::<Value>(&call.arguments_json)
                        .is_ok_and(|value| value["operation"] == "forget")
            });
    if !requested {
        return Ok(None);
    }
    let mut targets = Vec::new();
    for proposal in proposals {
        let mut request = proposal.map_err(decode_error)?;
        request.validate().map_err(invalid)?;
        expand_memory_target(references, &mut request)?;
        if let MemoryWriteRequest::Forget {
            memory_id,
            expected_revision,
        } = request
        {
            targets.push(MemoryForgetTarget {
                memory_id,
                expected_revision,
            });
        }
    }
    if targets.is_empty() {
        return Ok(None);
    }
    if targets.len() != calls.len() {
        return Err(invalid(
            "Forget must be the only operation in its tool batch",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    if targets.iter().any(|target| !seen.insert(&target.memory_id)) {
        return Err(invalid("Duplicate memory target in forget batch"));
    }
    Ok(Some(targets))
}

/// Accounting class depends on the proposed operation, including an invalid
/// request that consumed a durable slot before argument validation finished.
pub fn retrieval_call_kind(call: &ToolCall) -> Option<super::history::RetrievalCallKind> {
    use super::history::RetrievalCallKind;
    match call.name.as_str() {
        MEMORY_SEARCH => Some(RetrievalCallKind::Relevance),
        CONVERSATION_SEARCH => Some(
            if serde_json::from_str::<Value>(&call.arguments_json)
                .is_ok_and(|value| value["sort"] == "time")
            {
                RetrievalCallKind::TimeEnumeration
            } else {
                RetrievalCallKind::Relevance
            },
        ),
        CONVERSATION_READ | MEMORY_READ => Some(RetrievalCallKind::Read),
        _ => None,
    }
}

/// A committed write returns only its identity/version; other outcomes carry no memory body.
pub fn is_memory_write_acknowledgement(text: &str) -> bool {
    use desk_agent_protocol::ai_agent::memory::{MemoryWriteOutcome, MemoryWriteResult};
    serde_json::from_str::<MemoryWriteResult>(text).is_ok_and(|result| {
        result.control_receipt.is_none()
            && result.reason.is_some()
            && match result.outcome {
                MemoryWriteOutcome::Applied => result
                    .memory
                    .as_ref()
                    .is_some_and(|memory| !memory.memory_id.is_empty() && memory.revision > 0),
                _ => result.memory.is_none(),
            }
    })
}

pub fn is_data_tool(name: &str) -> bool {
    matches!(
        name,
        MEMORY_READ | MEMORY_SEARCH | MEMORY_MANAGE | CONVERSATION_SEARCH | CONVERSATION_READ
    )
}

fn invalid(message: impl Into<String>) -> AgentError {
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
    use crate::{
        ai_agent::test_support::personal_session,
        chat::{ChatMessage, ChatRole},
        model_message_labels::model_bound_user_message,
    };

    #[test]
    fn decode_feedback_names_known_fields_and_does_not_echo_values() {
        let limits = desk_agent_protocol::ai_agent::limits::AgentDataLimits::default();
        for (arguments, expected, hidden) in [
            (
                r#"{"operation":"remember","content":"one","content":"PRIVATE_VALUE"}"#,
                "duplicate field `content`",
                "PRIVATE_VALUE",
            ),
            (
                r#"{"operation":"remember"}"#,
                "missing field `summary`",
                "PRIVATE_VALUE",
            ),
            (
                r#"{"operation":"remember","summary":"ok"}"#,
                "missing field `content`",
                "PRIVATE_VALUE",
            ),
            (
                r#"{"operation":"PRIVATE_VALUE, expected pretend","summary":"ok","content":"ok"}"#,
                "unknown variant; expected",
                "PRIVATE_VALUE",
            ),
            (
                r#"{"operation":"remember","summary":"ok","content":123456789}"#,
                "invalid type; expected a string",
                "123456789",
            ),
            (
                r#"{"operation":"remember","summary":"ok","content":"ok","PRIVATE_VALUE":"secret"}"#,
                "unknown field; expected",
                "PRIVATE_VALUE",
            ),
            (
                "{\n\"operation\":\"remember\",\n\"content\":]}",
                "invalid JSON syntax at line 3",
                "PRIVATE_VALUE",
            ),
        ] {
            let proposal = call(
                "write",
                crate::tool_names::MEMORY_MANAGE,
                serde_json::json!({}),
            );
            let proposal = ToolCall {
                arguments_json: arguments.into(),
                ..proposal
            };
            let error = parse_with_limits(&proposal, &limits, &Default::default())
                .err()
                .expect("invalid input was accepted");
            assert_eq!(error.kind, AgentErrorKind::InvalidInput);
            assert!(error.safe_for_model);
            assert!(error.message.contains(expected), "{}", error.message);
            assert!(!error.message.contains(hidden), "{}", error.message);
        }
    }

    #[test]
    fn invalid_forget_batches_keep_decode_details_and_revision_fields() {
        for (arguments, expected) in [
            (
                r#"{"operation":"forget","memory_id":"memory-one"}"#,
                "missing field `expected_revision`",
            ),
            (
                r#"{"operation":"forget","memory_id":"memory-one","expected_revision":1,"expected_revision":2}"#,
                "duplicate field `expected_revision`",
            ),
            (
                r#"{"operation":"forget","memory_id":"memory-one","expected_revision":"PRIVATE_VALUE"}"#,
                "invalid type; expected u64",
            ),
            (
                r#"{"operation":"forget","memory_id":"memory-one","expected_revision":0}"#,
                "$.expected_revision",
            ),
        ] {
            let proposal = ToolCall {
                id: "forget".into(),
                name: crate::tool_names::MEMORY_MANAGE.into(),
                arguments_json: arguments.into(),
            };
            let error = prepare_memory_batch(&[proposal], &Default::default()).unwrap_err();
            assert!(error.message.contains(expected), "{}", error.message);
            assert!(!error.message.contains("PRIVATE_VALUE"));
        }
    }

    #[test]
    fn synchronous_writes_are_isolated_while_forget_keeps_its_complete_batch() {
        let write = ToolCall { id: "write".into(), name: crate::tool_names::MEMORY_MANAGE.into(), arguments_json: r#"{"operation":"remember","summary":"Prefer Chinese","content":"Prefer Chinese","source_refs":[{"kind":"input","id":"source","role":"evidence"}]}"#.into() };
        let query = ToolCall {
            id: "query".into(),
            name: crate::tool_names::MEMORY_SEARCH.into(),
            arguments_json: r#"{"queries":["language"]}"#.into(),
        };
        assert!(prepare_memory_batch(std::slice::from_ref(&write), &Default::default()).is_ok());
        assert!(prepare_memory_batch(&[query.clone(), query.clone()], &Default::default()).is_ok());
        assert!(prepare_memory_batch(&[write.clone(), query], &Default::default()).is_err());
        assert!(prepare_memory_batch(&[write.clone(), write], &Default::default()).is_err());
        let forget = |id: &str| {
            ToolCall { id: id.into(), name: crate::tool_names::MEMORY_MANAGE.into(), arguments_json: serde_json::json!({"operation":"forget","memory_id":crate::native_ids::stable(crate::native_ids::Kind::Memory, &id),"expected_revision":1}).to_string() }
        };
        let targets =
            prepare_memory_batch(&[forget("first"), forget("second")], &Default::default())
                .unwrap()
                .unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].expected_revision, 1);
        assert_ne!(targets[0].memory_id, targets[1].memory_id);
    }

    #[test]
    fn write_source_hint_uses_native_owner_provenance_and_is_byte_identical_across_turns() {
        let mut session = personal_session("actor", "root", "device");
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "account".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        session.conversation.push(
            model_bound_user_message(
                "owner-input-1".into(),
                "Use Chinese".into(),
                destination.clone(),
            )
            .unwrap(),
        );
        session.conversation.push(ChatMessage::text(
            "runtime-user",
            ChatRole::User,
            "runtime context",
        ));
        assert!(owner_input_source_ref_limit(&session).is_some());
        let first_tools = for_session(
            &session,
            &AgentDataSettings::default(),
            true,
            true,
            true,
            1000,
        );
        let first_desc = first_tools
            .iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
            .unwrap()
            .spec
            .description
            .clone();
        assert!(first_desc.contains(r#"{"kind":"input","id":"input:0","role":"evidence"}"#));
        assert!(!first_desc.contains("Use Chinese"));
        // Adding turns 2..8 must keep manage_memories.description byte-identical.
        for turn in 2..=8 {
            session.conversation.push(
                model_bound_user_message(
                    format!("owner-input-{turn}"),
                    format!("turn {turn} message"),
                    destination.clone(),
                )
                .unwrap(),
            );
            let tools = for_session(
                &session,
                &AgentDataSettings::default(),
                true,
                true,
                true,
                1000,
            );
            let desc = &tools
                .iter()
                .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
                .unwrap()
                .spec
                .description;
            assert_eq!(desc, &first_desc, "description changed on turn {turn}");
        }
        assert!(
            !for_session(
                &session,
                &AgentDataSettings::default(),
                true,
                false,
                true,
                1000
            )
            .iter()
            .any(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
        );
        session.agent_data.as_mut().unwrap().current_actor_input_seq += 1;
        assert!(owner_input_source_ref_limit(&session).is_none());
    }

    #[test]
    fn owner_input_references_count_back_from_the_producing_model_call() {
        let mut session = personal_session("actor", "root", "device");
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "account".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        let input = |id: &str| {
            model_bound_user_message(id.into(), format!("input {id}"), destination.clone()).unwrap()
        };
        session.conversation.push(input("older"));
        session.conversation.push(input("latest"));
        session
            .conversation
            .push(ChatMessage::text("bridge", ChatRole::User, "runtime input"));
        session
            .conversation
            .push(ChatMessage::agent_tool_calls("producer", "", Vec::new()));
        // Queued after the request was projected; it must not shift the count.
        session.conversation.push(input("queued"));
        let resolve = |reference: &str| {
            owner_input_message(&session, "producer", reference)
                .map(|message| message.message_id.clone())
        };
        assert_eq!(resolve("input:0").as_deref(), Some("latest"));
        assert_eq!(resolve("input:1").as_deref(), Some("older"));
        for unresolved in [
            "input:2", "input:01", "input:-1", "input:", "src_h42i", "latest",
        ] {
            assert_eq!(resolve(unresolved), None, "{unresolved}");
        }
        assert_eq!(owner_input_message(&session, "missing", "input:0"), None);
    }

    #[test]
    fn owner_input_locators_are_bounded_and_exclude_runtime_bridges() {
        let mut session = personal_session("actor", "root", "device");
        let destination = desk_agent_protocol::data_lineage::DestinationIdentity::Model {
            connection_id: "account".into(),
            connection_revision: 1,
            model_id: "model".into(),
            profile_revision: 1,
        };
        for id in ["older", "fact", "confirmation"] {
            session.conversation.push(
                model_bound_user_message(
                    id.into(),
                    format!("private input {id}"),
                    destination.clone(),
                )
                .unwrap(),
            );
        }
        session
            .conversation
            .push(ChatMessage::text("bridge", ChatRole::User, "runtime input"));
        session
            .agent_data
            .as_mut()
            .unwrap()
            .limits
            .memory
            .source_refs = 2;
        assert_eq!(owner_input_source_ref_limit(&session), Some(2));
        let tools = for_session(
            &session,
            &AgentDataSettings::default(),
            true,
            true,
            true,
            1000,
        );
        let description = &tools
            .iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
            .unwrap()
            .spec
            .description;
        assert!(description.contains("input:0"));
        assert!(description.contains("input:1"));
        assert!(!description.contains("private input") && !description.contains("runtime input"));

        session
            .agent_data
            .as_mut()
            .unwrap()
            .limits
            .memory
            .source_refs = 1;
        let single_tools = for_session(
            &session,
            &AgentDataSettings::default(),
            true,
            true,
            true,
            1000,
        );
        let single_description = &single_tools
            .iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_MANAGE)
            .unwrap()
            .spec
            .description;
        assert!(single_description.contains("input:0"));
        assert!(!single_description.contains("input:1"));
    }

    #[test]
    fn write_source_hint_requires_a_native_owner_message_and_an_eligible_session() {
        let mut session = personal_session("actor", "root", "device");
        session.conversation.push(ChatMessage::text(
            "owner-input",
            ChatRole::User,
            "Use Chinese",
        ));
        assert!(owner_input_source_ref_limit(&session).is_none());
        session.agent_data.as_mut().unwrap().temporary = true;
        assert!(
            for_session(
                &session,
                &AgentDataSettings::default(),
                true,
                true,
                true,
                1000
            )
            .is_empty()
        );
    }

    fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        }
    }

    #[test]
    fn data_tools_never_claim_a_device_capability_and_clear_is_not_a_model_operation() {
        let mut registry = memory_registry(&Default::default());
        registry.extend(conversation_registry(&Default::default()));
        assert!(
            registry
                .iter()
                .all(|tool| tool.required_device_capability.is_none())
        );
        assert!(
            parse(&call(
                "c",
                crate::tool_names::MEMORY_MANAGE,
                json!({"operation":"clear"})
            ))
            .is_err()
        );
        assert!(
            parse(&call(
                "c",
                crate::tool_names::MEMORY_MANAGE,
                json!({"operation":"forget","memory_id":"m1"})
            ))
            .is_err()
        );
        assert!(parse(&call("c", crate::tool_names::MEMORY_MANAGE, json!({"operation":"forget","memory_id":"m1","expected_revision":1,"actor_id":"other"}))).is_err());
    }

    #[test]
    fn forget_batch_cannot_mix_reads_or_updates_and_targets_are_versioned() {
        let forget = call(
            "c1",
            crate::tool_names::MEMORY_MANAGE,
            json!({"operation":"forget","memory_id":"m1","expected_revision":2}),
        );
        assert_eq!(
            forget_batch(std::slice::from_ref(&forget), &Default::default())
                .unwrap()
                .unwrap()[0]
                .expected_revision,
            2
        );
        let read = call(
            "c2",
            crate::tool_names::MEMORY_SEARCH,
            json!({"queries":["language"]}),
        );
        assert!(forget_batch(&[forget.clone(), read], &Default::default()).is_err());
        for extra in [r#", "expected_revision":2}"#, r#", "operation":"forget"}"#] {
            let mut duplicate = forget.clone();
            duplicate.arguments_json = format!(
                "{}{}",
                duplicate.arguments_json.trim_end_matches('}'),
                extra
            );
            assert!(forget_batch(&[duplicate], &Default::default()).is_err());
        }
        assert!(forget_batch(&[forget.clone(), forget], &Default::default()).is_err());
    }

    #[test]
    fn configured_tool_schema_and_external_model_parsing_share_limits() {
        let mut limits = desk_agent_protocol::ai_agent::limits::AgentDataLimits::default();
        limits.memory.draft_bytes = 65536;
        limits.memory.source_refs = 9;
        limits.retrieval.query_groups = 6;
        limits.retrieval.query_chars = 300;
        limits.retrieval.relevance_hits = 13;
        let tools = memory_registry(&limits);
        let search = tools
            .iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_SEARCH)
            .unwrap();
        assert_eq!(
            search.spec.parameters_schema["properties"]["queries"]["maxItems"],
            6
        );
        assert_eq!(
            search.spec.parameters_schema["properties"]["queries"]["items"]["maxLength"],
            300
        );
        assert_eq!(
            search.spec.parameters_schema["properties"]["limit"]["maximum"],
            13
        );
        let conversation = conversation_registry(&limits);
        assert_eq!(
            conversation[0].spec.parameters_schema["properties"]["queries"]["maxItems"],
            6
        );
        assert_eq!(
            conversation[0].spec.parameters_schema["properties"]["queries"]["items"]["maxLength"],
            300
        );
        assert!(
            !conversation[0]
                .spec
                .description
                .contains("300 Unicode characters")
        );
        let call = ToolCall {
            id: "query".into(),
            name: crate::tool_names::MEMORY_SEARCH.into(),
            arguments_json: serde_json::json!({"queries": vec!["中🙂".repeat(150); 6], "limit":13})
                .to_string(),
        };
        parse_with_limits(&call, &limits, &Default::default()).unwrap();
        assert!(parse_with_limits(&call, &Default::default(), &Default::default()).is_err());
        let call = ToolCall { id: "write".into(), name: crate::tool_names::MEMORY_MANAGE.into(), arguments_json: serde_json::json!({"operation":"remember","summary":"long memory","content":"x".repeat(40000),"source_refs":[{"kind":"input","id":"input","revision":1,"role":"evidence"}]}).to_string() };
        parse_with_limits(&call, &limits, &Default::default()).unwrap();
        assert!(parse_with_limits(&call, &Default::default(), &Default::default()).is_err());
    }
    #[test]
    fn read_tools_use_configured_schema_defaults_and_validate_explicit_limits() {
        let mut limits = desk_agent_protocol::ai_agent::limits::AgentDataLimits::default();
        for maximum in [2048, 128 * 1024] {
            limits.retrieval.episode.response_bytes = maximum;
            limits.retrieval.read_messages = 60;
            let mut tools = conversation_registry(&limits);
            tools.extend(memory_registry(&limits));
            for name in [
                crate::tool_names::CONVERSATION_READ,
                crate::tool_names::MEMORY_READ,
            ] {
                let schema = &tools
                    .iter()
                    .find(|tool| tool.name() == name)
                    .unwrap()
                    .spec
                    .parameters_schema;
                assert_eq!(schema["properties"]["max_bytes"]["maximum"], maximum);
                let mut call = ToolCall {
                    id: "read".into(),
                    name: name.into(),
                    arguments_json: if name == crate::tool_names::MEMORY_READ {
                        r#"{"target":"source","source_id":"source"}"#.into()
                    } else {
                        r#"{"source_id":"source"}"#.into()
                    },
                };
                match parse_with_limits(&call, &limits, &Default::default()).unwrap() {
                    ParsedDataCall::ReadConversation(request) => {
                        assert_eq!(request.max_bytes, maximum);
                        assert_eq!(request.limit, 10);
                    }
                    ParsedDataCall::ReadMemorySource { max_bytes, .. } => {
                        assert_eq!(max_bytes, maximum)
                    }
                    _ => panic!("unexpected read tool"),
                }
                call.arguments_json = if name == crate::tool_names::MEMORY_READ {
                    serde_json::json!({"target":"source","source_id":"source","max_bytes":maximum+1})
                } else {
                    serde_json::json!({"source_id":"source","max_bytes":maximum+1})
                }
                .to_string();
                assert!(parse_with_limits(&call, &limits, &Default::default()).is_err());
                for malformed in [
                    r#"{"source_id":"source","source_id":"other"}"#,
                    r#"{"source_id":"source","max_bytes":null}"#,
                    r#"{"source_id":"source","max_bytes":4,"max_bytes":8}"#,
                    r#"{"source_id":"source","unknown":1}"#,
                ] {
                    call.arguments_json = malformed.into();
                    assert!(parse_with_limits(&call, &limits, &Default::default()).is_err());
                }
            }
            let call = ToolCall {
                id: "window".into(),
                name: crate::tool_names::CONVERSATION_READ.into(),
                arguments_json:
                    serde_json::json!({"source_id":"source","limit":60,"max_bytes":maximum})
                        .to_string(),
            };
            assert!(matches!(
                parse_with_limits(&call, &limits, &Default::default()).unwrap(),
                ParsedDataCall::ReadConversation(_)
            ));
        }
    }
    #[test]
    fn memory_history_uses_configured_read_limits_and_original_memory_gates() {
        let mut limits = desk_agent_protocol::ai_agent::limits::AgentDataLimits::default();
        limits.retrieval.read_messages = 37;
        let mut request = call(
            "history",
            crate::tool_names::MEMORY_READ,
            json!({"target":"history","memory_id":"memory"}),
        );
        let ParsedDataCall::ReadMemoryHistory(parsed) =
            parse_with_limits(&request, &limits, &Default::default()).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(parsed.limit, 37);
        assert_eq!(
            retrieval_call_kind(&request),
            Some(super::super::history::RetrievalCallKind::Read)
        );
        let registered = memory_registry(&limits)
            .into_iter()
            .find(|tool| tool.name() == crate::tool_names::MEMORY_READ)
            .unwrap();
        assert_eq!(
            registered.spec.parameters_schema["properties"]["limit"]["maximum"],
            37
        );
        assert!(is_data_tool(crate::tool_names::MEMORY_READ));
        for arguments in [
            json!({"memory_id":"memory","limit":0}),
            json!({"memory_id":"memory","limit":38}),
            json!({"memory_id":"memory","limit":null}),
            json!({"memory_id":"memory","actor_id":"other"}),
        ] {
            request.arguments_json = arguments.to_string();
            assert!(parse_with_limits(&request, &limits, &Default::default()).is_err());
        }
        let mut session = super::super::test_support::personal_session("owner", "root", "device");
        assert!(session_allows(&registered, &session));
        session.agent_data.as_mut().unwrap().temporary = true;
        assert!(!session_allows(&registered, &session));
    }
}

#[cfg(test)]
mod alias_tests {
    use super::*;

    #[test]
    fn memory_aliases_expand_after_exact_argument_parsing() {
        let native = crate::native_ids::stable(crate::native_ids::Kind::Memory, &"fact");
        let mut references = UiReferenceState::default();
        references
            .register_records("memory_id", std::iter::once(native.as_str()))
            .unwrap();
        let call = |name: &str, arguments: Value| ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments_json: arguments.to_string(),
        };
        let limits = Default::default();
        let history = call(
            crate::tool_names::MEMORY_READ,
            json!({"target":"history","memory_id":"mem1"}),
        );
        match parse_with_limits(&history, &limits, &references).unwrap() {
            ParsedDataCall::ReadMemoryHistory(request) => assert_eq!(request.memory_id, native),
            _ => panic!("history request"),
        }
        let read = call(
            crate::tool_names::MEMORY_READ,
            json!({"target":"current","memory_ids":["mem1", "mem1"]}),
        );
        match parse_with_limits(&read, &limits, &references).unwrap() {
            ParsedDataCall::ReadMemories(request) => {
                assert_eq!(request.memory_ids, vec![native.clone()])
            }
            _ => panic!("read request"),
        }
        assert_eq!(
            retrieval_call_kind(&read),
            Some(super::super::history::RetrievalCallKind::Read)
        );
        assert!(is_data_tool(crate::tool_names::MEMORY_READ));
        let forget = call(
            crate::tool_names::MEMORY_MANAGE,
            json!({"operation":"forget","memory_id":"mem1","expected_revision":1}),
        );
        let targets = forget_batch(std::slice::from_ref(&forget), &references)
            .unwrap()
            .unwrap();
        assert_eq!(targets[0].memory_id, native);
        match parse_with_limits(&forget, &limits, &references).unwrap() {
            ParsedDataCall::ManageMemory(MemoryWriteRequest::Forget { memory_id, .. }) => {
                assert_eq!(memory_id, native)
            }
            _ => panic!("forget request"),
        }
        for unknown in [
            call(crate::tool_names::MEMORY_READ, json!({"memory_id":"mem9"})),
            call(
                crate::tool_names::MEMORY_MANAGE,
                json!({"operation":"forget","memory_id":"mem9","expected_revision":1}),
            ),
        ] {
            assert!(parse_with_limits(&unknown, &limits, &references).is_err());
        }
        assert!(
            forget_batch(
                &[call(
                    crate::tool_names::MEMORY_MANAGE,
                    json!({"operation":"forget","memory_id":"mem9","expected_revision":1}),
                )],
                &references
            )
            .is_err()
        );
    }
}
