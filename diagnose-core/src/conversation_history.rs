//! Bounded, explicit retrieval of older user-visible turns from the same session.
//!
//! The complete transcript remains durable for the owner UI, but it is not sent
//! wholesale to the model. This BaseTool pages backward through user/agent
//! text only, omits tool inputs/results and internal control messages, and keeps
//! the source envelopes needed for the ordinary model-egress authorizer.

use std::collections::BTreeSet;

use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    chat::{ChatMessage, ChatRole, ToolCall, ToolSpec},
    registry::{RegisteredTool, ToolEffect},
};

pub const LOAD_CONVERSATION_HISTORY_TOOL_NAME: &str = "load_conversation_history";
pub const MAX_HISTORY_MESSAGES_PER_CALL: usize = 20;
pub const MAX_HISTORY_RESULT_BYTES: usize = 32 * 1024;
pub const MAX_HISTORY_LOOKUPS_PER_FOCUS: u16 = 8;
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
}

fn default_limit() -> usize {
    6
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessageProjection {
    pub message_id: String,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessageProjection>,
    pub unavailable_count: usize,
    pub availability_notice: String,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HistoryLoadResult {
    pub content: String,
    pub source_messages: Vec<ChatMessage>,
}

pub fn conversation_history_tool_registry() -> Vec<RegisteredTool> {
    vec![RegisteredTool {
        spec: ToolSpec {
            name: crate::conversation_attachment::READ_ATTACHMENT_TOOL.into(),
            description: "Read an immutable attachment from this conversation by attachment_id. When a tool result is externalized, read it before interpreting its content or taking dependent actions. Owner-uploaded files listed in the work_state owner-uploaded files section are read as text attachments. JSON supports original ordered pages, never search; narrow the source tool's parameters for filtered JSON. Without queries, a page returns content: one contiguous text that starts at content.start_line (a non-zero content.byte_offset_in_line continues a line split by the previous page) and fills up to max_bytes; pass the returned cursor to continue. Text supports literal OR queries and grep-like context lines, returned as numbered lines; each page reports total_lines stored. A source_truncated part holds only the beginning of the source output, so its end is not stored. Images return historical pixels, never fresh desktop observations. Deleted or automatically evicted contents cannot be recovered; never repeat a side effect to recreate them. After you use a page, its body may become a short receipt when you answer, settle a goal segment, submit a yielding child report, or need room before summarization. Reopen the attachment if you need the body again. Rereading requires an available attachment and remaining read budget.".into(),
            parameters_schema: json!({"type":"object", "required":["attachment_id"], "properties":{
                "attachment_id":{"description":"Copy the attachment_id shown in the result, such as att3.","type":"string","minLength":1,"maxLength":256},
                "cursor":{"type":"string"},
                "queries":{"description":"Text attachments only. Omit for JSON and images. JSON must be read with attachment_id and optional cursor/max_bytes, never queries.","type":"array","items":{"type":"string"},"minItems":1,"maxItems":8},
                "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "ignore_case":{"type":"boolean","default":false},
                "before_context":{"type":"integer","minimum":0,"maximum":10},
                "after_context":{"type":"integer","minimum":0,"maximum":10},
                "max_bytes":{"type":"integer","minimum":4,"maximum":32768,"default":32768}},
                "additionalProperties":false}),
        },
        required_device_capability: None,
        effect: ToolEffect::ConversationHistory,
    }, RegisteredTool {
        spec: ToolSpec {
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            description: "Load one bounded page of older compacted user/agent text from this same conversation. Pass around_message_id (e.g. msg4 from the summary or work_state) to inspect turns around a cited message, or before_message_id to page backward (mutually exclusive). Tool calls, permission authority, schemas, attachments, and raw evidence are never returned.".into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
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
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_HISTORY_MESSAGES_PER_CALL,
                        "default": 6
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
    policy: Option<&crate::model_egress::ModelEgressPolicy>,
    now_unix_ms: u64,
) -> Result<HistoryLoadResult, AgentError> {
    load_history_page_bounded(call, conversation, policy, None, now_unix_ms)
}

pub fn load_history_page_bounded(
    call: &ToolCall,
    conversation: &[ChatMessage],
    policy: Option<&crate::model_egress::ModelEgressPolicy>,
    covered_through: Option<&str>,
    _now_unix_ms: u64,
) -> Result<HistoryLoadResult, AgentError> {
    if call.name != LOAD_CONVERSATION_HISTORY_TOOL_NAME {
        return Err(invalid("invalid history tool"));
    }
    let input: HistoryInput =
        serde_json::from_str(&call.arguments_json).map_err(|_| invalid("invalid history input"))?;
    if input.limit == 0 || input.limit > MAX_HISTORY_MESSAGES_PER_CALL {
        return Err(invalid("history limit is out of range"));
    }
    if input.before_message_id.is_some() && input.around_message_id.is_some() {
        return Err(invalid(
            "before_message_id and around_message_id are mutually exclusive",
        ));
    }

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

    let (selected, has_more): (Vec<&ChatMessage>, bool) = match (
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
                    "This message is already in your context; load_conversation_history only loads older messages covered by the checkpoint.",
                ));
            }
            let eligible = conversation[..before]
                .iter()
                .filter(|message| is_visible_history_message(message))
                .collect::<Vec<_>>();
            let start = eligible.len().saturating_sub(input.limit);
            (eligible[start..].to_vec(), start > 0)
        }
        (None, Some(id)) => {
            let anchor = conversation
                .iter()
                .position(|message| message.message_id == id)
                .ok_or_else(|| invalid("unknown history cursor"))?;
            if covered_through.is_some() && anchor >= covered_end {
                return Err(invalid(
                    "This message is already in your context; load_conversation_history only loads older messages covered by the checkpoint.",
                ));
            }
            let eligible = conversation[..covered_end]
                .iter()
                .enumerate()
                .filter(|(_, message)| is_visible_history_message(message))
                .collect::<Vec<_>>();
            if eligible.is_empty() {
                (Vec::new(), false)
            } else {
                let center = eligible
                    .iter()
                    .position(|(idx, _)| *idx >= anchor)
                    .unwrap_or(eligible.len() - 1);
                let half_before = input.limit / 2;
                let mut start = center.saturating_sub(half_before);
                let end = (start + input.limit).min(eligible.len());
                start = end.saturating_sub(input.limit);
                (
                    eligible[start..end].iter().map(|(_, m)| *m).collect(),
                    start > 0,
                )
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
                .filter(|message| is_visible_history_message(message))
                .collect::<Vec<_>>();
            let start = eligible.len().saturating_sub(input.limit);
            (eligible[start..].to_vec(), start > 0)
        }
        (Some(_), Some(_)) => unreachable!("mutual exclusion checked above"),
    };
    // Page before filtering so an unavailable page still advances the cursor.
    // Never renew source authority or include unavailable source text/lineage.
    let available = selected
        .iter()
        .copied()
        .filter(|message| {
            message.data_envelope.as_ref().is_some_and(|envelope| {
                envelope.validate().is_ok()
                    && policy.is_none_or(|policy| {
                        envelope.allowed_destinations.iter().any(|allowed| {
                            crate::model_egress::same_recipient(allowed, &policy.destination)
                        })
                    })
            })
        })
        .collect::<Vec<_>>();
    let page = HistoryPage {
        unavailable_count: selected.len() - available.len(),
        availability_notice: "Unavailable history is omitted because its model authorization is missing or does not cover the current model. Do not infer omitted content; ask the user or obtain fresh authorized evidence if needed.".into(),
        messages: available
            .iter()
            .map(|message| HistoryMessageProjection {
                message_id: message.message_id.clone(),
                role: message.role.as_str().into(),
                text: {
                    let mut projected = (**message).clone();
                    crate::ui_model_ids::project_tool_message(&mut projected, None);
                    projected.text
                },
            })
            .collect(),
        has_more,
        next_before_message_id: selected.first().map(|message| message.message_id.clone()),
    };
    let content = serde_json::to_string(&page).map_err(|_| invalid("history projection failed"))?;
    if content.len() > MAX_HISTORY_RESULT_BYTES {
        return Err(invalid("history page exceeds the byte limit"));
    }
    let mut envelope_ids = BTreeSet::new();
    let source_messages = available
        .iter()
        .filter(|message| {
            message
                .data_envelope
                .as_ref()
                .is_some_and(|envelope| envelope_ids.insert(envelope.envelope_id.clone()))
        })
        .map(|message| (*message).clone())
        .collect();
    Ok(HistoryLoadResult {
        content,
        source_messages,
    })
}

fn is_visible_user_message(message: &ChatMessage) -> bool {
    message.role == ChatRole::User && !crate::permission_resume::is_resume_control_message(message)
}

fn is_visible_history_message(message: &ChatMessage) -> bool {
    matches!(message.role, ChatRole::User | ChatRole::Assistant)
        && !crate::permission_resume::is_resume_control_message(message)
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
    #[test]
    fn attachment_query_field_discloses_json_restriction() {
        let tools = conversation_history_tool_registry();
        let read = &tools[0].spec;
        assert!(
            read.description
                .contains("JSON supports original ordered pages, never search")
        );
        assert!(
            read.parameters_schema["properties"]["queries"]["description"]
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
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"limit":5}"#.into(),
        };
        let result = load_history_page(&call, &[original, bridge], Some(&policy), 1_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        // The actual current user requirement remains the paging boundary.
        assert!(page.messages.is_empty());
        assert!(result.source_messages.is_empty());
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
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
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
        assert_eq!(result.source_messages.len(), 3);
        assert!(!result.content.contains("other-model secret"));
        assert!(!result.content.contains("unlabeled secret"));
        call.arguments_json = r#"{"limit":4,"before_message_id":"expired"}"#.into();
        let result = load_history_page(&call, &conversation, Some(&policy), 100_000).unwrap();
        let page: HistoryPage = serde_json::from_str(&result.content).unwrap();
        assert_eq!(page.messages[0].message_id, "valid");
        assert!(!page.has_more);
        let derived = crate::model_message_labels::conversation_history_result_envelope(
            valid.data_envelope.as_ref(),
            &result.source_messages,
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
                name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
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
        assert_eq!(result.source_messages.len(), 2);
    }

    #[test]
    fn rejects_unknown_cursor_and_oversized_single_page() {
        let conversation = vec![labeled("u1", ChatRole::User, &"x".repeat(40_000))];
        let unknown = ToolCall {
            id: "history".into(),
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"before_message_id":"missing"}"#.into(),
        };
        assert!(load_history_page(&unknown, &conversation, None, 0).is_err());
        let current = labeled("u2", ChatRole::User, "current");
        let oversized = [conversation[0].clone(), current];
        let first = ToolCall {
            id: "history".into(),
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"limit":1}"#.into(),
        };
        assert!(load_history_page(&first, &oversized, None, 0).is_err());
    }

    #[test]
    fn around_message_id_windows_covered_history_and_rejects_post_checkpoint_and_mutex() {
        let mut conversation = (1..=10)
            .map(|i| {
                let role = if i % 2 == 1 {
                    ChatRole::User
                } else {
                    ChatRole::Assistant
                };
                labeled(&format!("m{i}"), role, &format!("turn {i}"))
            })
            .collect::<Vec<_>>();
        // Insert a post-checkpoint turn m11 after covered_through = m8.
        conversation.push(labeled("m11", ChatRole::User, "after checkpoint"));

        // Default limit = 6 when omitted, bounded by covered_through = m8.
        let default_call = ToolCall {
            id: "h-default".into(),
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: "{}".into(),
        };
        let default_res =
            load_history_page_bounded(&default_call, &conversation, None, Some("m8"), 0).unwrap();
        let default_page: HistoryPage = serde_json::from_str(&default_res.content).unwrap();
        assert_eq!(default_page.messages.len(), 6);
        assert_eq!(default_page.messages[0].message_id, "m3");
        assert_eq!(default_page.messages[5].message_id, "m8");
        assert!(default_page.has_more);

        // around_message_id centers a 4-message window around m4 within covered m1..=m8.
        let around_call = ToolCall {
            id: "h-around".into(),
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"around_message_id":"m4","limit":4}"#.into(),
        };
        let around_res =
            load_history_page_bounded(&around_call, &conversation, None, Some("m8"), 0).unwrap();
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
            name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
            arguments_json: r#"{"before_message_id":"m4","around_message_id":"m4"}"#.into(),
        };
        assert!(
            load_history_page_bounded(&mutex_call, &conversation, None, Some("m8"), 0).is_err()
        );

        // Reject message after covered_through with "already in your context".
        for args in [
            r#"{"before_message_id":"m9"}"#,
            r#"{"around_message_id":"m11"}"#,
        ] {
            let err = load_history_page_bounded(
                &ToolCall {
                    id: "h-new".into(),
                    name: LOAD_CONVERSATION_HISTORY_TOOL_NAME.into(),
                    arguments_json: args.into(),
                },
                &conversation,
                None,
                Some("m8"),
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
}
