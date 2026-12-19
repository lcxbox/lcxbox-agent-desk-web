//! Internal run-control tool for the model-maintained task-status projection.
//!
//! This tool updates only [`PersistedAgentSession`](crate::session::PersistedAgentSession)
//! UX state. It is not a Provider capability, cannot authorize or dispatch work,
//! and is exposed independently of device grants.

use std::collections::BTreeSet;

use desk_agent_protocol::{AgentError, AgentErrorKind};
use serde::{Deserialize, Deserializer};
use serde_json::json;

use crate::chat::{ToolCall, ToolSpec};
use crate::dynamic_run::{
    MAX_TASK_DESCRIPTION_BYTES, MAX_TASK_NOTE_BYTES, MAX_TASK_STATUS_ITEMS,
    TASK_STATUS_PROJECTION_SCHEMA_VERSION, TaskStatus, TaskStatusItem, TaskStatusProjection,
};
use crate::registry::{RegisteredTool, ToolEffect};

pub const UPDATE_TASK_STATUS_TOOL_NAME: &str = "update_task_status";

/// Result of validating and applying an `update_task_status` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltTaskStatusUpdate {
    pub projection: TaskStatusProjection,
    pub finalize: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskStatusUpdateParams {
    #[serde(default)]
    merge: bool,
    #[serde(default)]
    finalize: bool,
    items: Vec<TaskStatusUpdateItem>,
}

fn deserialize_three_state_note<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskStatusUpdateItem {
    item_id: String,
    #[serde(default)]
    description: Option<String>,
    status: TaskStatus,
    /// `None` = omitted (preserve existing in merge mode),
    /// `Some(None)` = explicit JSON `null` (clear note),
    /// `Some(Some(s))` = replace note.
    #[serde(default, deserialize_with = "deserialize_three_state_note")]
    note: Option<Option<String>>,
}

fn invalid(detail: impl std::fmt::Display) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: format!("invalid update_task_status arguments: {detail}"),
        retryable: false,
        safe_for_model: true,
        error_code: None,
    }
}

fn validate_item_id_chars(item_id: &str) -> Result<(), AgentError> {
    if item_id.chars().any(char::is_control) {
        return Err(invalid("item_id cannot contain control characters"));
    }
    Ok(())
}

/// The internal task-projection tool. The placeholder capability is ignored by
/// [`ToolEffect::RunProjection`] exposure and grants no device authority.
pub fn task_status_tool_registry() -> Vec<RegisteredTool> {
    vec![RegisteredTool {
        spec: ToolSpec {
            name: UPDATE_TASK_STATUS_TOOL_NAME.into(),
            description: "Update the user-visible task status assessment for this run. Use stable item_id values across updates. Omit merge (or set merge=false) to replace the whole list with description required on every item. Set merge=true to patch only changed items by item_id while keeping untouched items, omitted descriptions, and omitted notes; pass note=null to clear a note. Set finalize=true only on the single final update together with your final answer text when all items are done, skipped, or blocked (empty items rejected). This is an AI assessment only: it cannot authorize, execute, or prove durable work complete.".into(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "merge": {
                        "type": "boolean",
                        "default": false,
                        "x-canonical-omit-default": true,
                        "description": "When true, patch existing items by item_id instead of replacing the entire checklist."
                    },
                    "finalize": {
                        "type": "boolean",
                        "default": false,
                        "x-canonical-omit-default": true,
                        "description": "When true with a non-empty final answer in the same response and all items terminal, settles the turn immediately without an extra model round."
                    },
                    "items": {
                        "type": "array",
                        "maxItems": MAX_TASK_STATUS_ITEMS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "item_id": {"type": "string", "maxLength": 128},
                                "description": {"type": "string", "maxLength": MAX_TASK_DESCRIPTION_BYTES},
                                "status": {"type": "string", "enum": ["todo", "in_progress", "blocked", "done", "skipped"], "description": "Valid status values: todo, in_progress, blocked, done, skipped (never pending)."},
                                "note": {"type": ["string", "null"], "maxLength": MAX_TASK_NOTE_BYTES}
                            },
                            "required": ["item_id", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["items"],
                "additionalProperties": false
            }),
        },
        required_device_capability: None,
        effect: ToolEffect::RunProjection,
    }]
}

/// Parse a model call and bind all authority-controlled projection fields.
/// Revision, timestamp, step identity, and source message IDs never come from model JSON.
pub fn build_task_status_projection(
    call: &ToolCall,
    existing: Option<&TaskStatusProjection>,
    issuing_message_id: &str,
    updated_at: String,
    step_id: String,
) -> Result<BuiltTaskStatusUpdate, AgentError> {
    if call.name != UPDATE_TASK_STATUS_TOOL_NAME {
        return Err(invalid(format!("unexpected tool `{}`", call.name)));
    }
    let params: TaskStatusUpdateParams =
        serde_json::from_str(&call.arguments_json).map_err(|error| invalid(error.to_string()))?;
    // Reject finalize with an empty patch before merging so an already-terminal list cannot be closed by a no-op call.
    if params.finalize && params.items.is_empty() {
        return Err(invalid("finalize=true requires non-empty items"));
    }
    let current_revision = existing.map_or(0, |projection| projection.revision);
    let revision = current_revision
        .checked_add(1)
        .ok_or_else(|| invalid("projection revision exhausted"))?;
    let mut patch_ids = BTreeSet::new();
    for item in &params.items {
        validate_item_id_chars(&item.item_id)?;
        if !patch_ids.insert(item.item_id.as_str()) {
            return Err(invalid(format!("duplicate item_id `{}`", item.item_id)));
        }
    }
    let items = if params.merge {
        let Some(base) = existing else {
            return Err(invalid("merge=true requires an existing task checklist"));
        };
        let mut merged = base.items.clone();
        for patch in params.items {
            if let Some(target) = merged.iter_mut().find(|item| item.item_id == patch.item_id) {
                target.status = patch.status;
                if let Some(description) = patch.description {
                    target.description = description;
                    target.description_source_message_id = Some(issuing_message_id.to_owned());
                }
                match patch.note {
                    None => {}
                    Some(None) => {
                        target.note = None;
                        target.note_source_message_id = None;
                    }
                    Some(Some(note)) => {
                        target.note = Some(note);
                        target.note_source_message_id = Some(issuing_message_id.to_owned());
                    }
                }
                target.last_updated_step_id = step_id.clone();
            } else {
                let description = patch
                    .description
                    .ok_or_else(|| invalid("new item in merge=true requires description"))?;
                let note = patch.note.flatten();
                let note_source_message_id = note.as_ref().map(|_| issuing_message_id.to_owned());
                merged.push(TaskStatusItem {
                    item_id: patch.item_id,
                    description,
                    status: patch.status,
                    note,
                    last_updated_step_id: step_id.clone(),
                    item_id_source_message_id: Some(issuing_message_id.to_owned()),
                    description_source_message_id: Some(issuing_message_id.to_owned()),
                    note_source_message_id,
                });
            }
        }
        merged
    } else {
        let mut replaced = Vec::with_capacity(params.items.len());
        for item in params.items {
            let description = item
                .description
                .ok_or_else(|| invalid("description is required when merge is false"))?;
            let note = item.note.flatten();
            let note_source_message_id = note.as_ref().map(|_| issuing_message_id.to_owned());
            replaced.push(TaskStatusItem {
                item_id: item.item_id,
                description,
                status: item.status,
                note,
                last_updated_step_id: step_id.clone(),
                item_id_source_message_id: Some(issuing_message_id.to_owned()),
                description_source_message_id: Some(issuing_message_id.to_owned()),
                note_source_message_id,
            });
        }
        replaced
    };
    let projection = TaskStatusProjection {
        schema_version: TASK_STATUS_PROJECTION_SCHEMA_VERSION,
        revision,
        items,
        updated_at,
    };
    projection
        .validate()
        .map_err(|error| invalid(error.to_string()))?;
    if params.finalize
        && (projection.items.is_empty()
            || projection
                .items
                .iter()
                .any(|item| !item.status.is_terminal()))
    {
        return Err(invalid(
            "finalize=true requires a non-empty checklist where every item is done, skipped, or blocked",
        ));
    }
    Ok(BuiltTaskStatusUpdate {
        projection,
        finalize: params.finalize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(arguments_json: &str) -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            name: UPDATE_TASK_STATUS_TOOL_NAME.into(),
            arguments_json: arguments_json.into(),
        }
    }

    #[test]
    fn authority_binds_revision_time_step_and_sources() {
        let built = build_task_status_projection(
            &call(r#"{"items":[{"item_id":"inspect","description":"Inspect workbook","status":"in_progress","note":"first"}]}"#),
            None,
            "msg-a",
            "2026-08-26T00:00:00Z".into(),
            "step-a".into(),
        )
        .unwrap();
        assert!(!built.finalize);
        assert_eq!(built.projection.revision, 1);
        assert_eq!(built.projection.updated_at, "2026-08-26T00:00:00Z");
        let item = &built.projection.items[0];
        assert_eq!(item.last_updated_step_id, "step-a");
        assert_eq!(item.item_id_source_message_id.as_deref(), Some("msg-a"));
        assert_eq!(item.description_source_message_id.as_deref(), Some("msg-a"));
        assert_eq!(item.note_source_message_id.as_deref(), Some("msg-a"));
    }

    #[test]
    fn rejects_unknown_fields_duplicate_ids_and_control_chars() {
        assert!(
            build_task_status_projection(
                &call("{}"),
                None,
                "msg-a",
                "2026-08-26T00:00:00Z".into(),
                "step-a".into(),
            )
            .is_err()
        );
        assert!(
            build_task_status_projection(
                &call(r#"{"items":[],"grant_id":"not-authority"}"#),
                None,
                "msg-a",
                "2026-08-26T00:00:00Z".into(),
                "step-a".into(),
            )
            .is_err()
        );
        assert!(build_task_status_projection(
            &call(r#"{"items":[{"item_id":"x","description":"one","status":"todo"},{"item_id":"x","description":"two","status":"done"}]}"#),
            None,
            "msg-a",
            "2026-08-26T00:00:00Z".into(),
            "step-a".into(),
        )
        .is_err());
        assert!(
            build_task_status_projection(
                &call(
                    r#"{"items":[{"item_id":"a\nb","description":"newline id","status":"todo"}]}"#
                ),
                None,
                "msg-a",
                "2026-08-26T00:00:00Z".into(),
                "step-a".into(),
            )
            .is_err()
        );
    }

    #[test]
    fn merge_preserves_untouched_items_lineage_and_three_state_note() {
        let initial = build_task_status_projection(
            &call(r#"{"items":[{"item_id":"a","description":"Step A","status":"in_progress","note":"n1"},{"item_id":"b","description":"Step B","status":"todo","note":"n2"}]}"#),
            None,
            "msg-1",
            "2026-08-26T00:00:00Z".into(),
            "step-1".into(),
        )
        .unwrap()
        .projection;

        assert!(
            build_task_status_projection(
                &call(r#"{"merge":true,"items":[{"item_id":"a","status":"done"}]}"#),
                None,
                "msg-2",
                "2026-08-26T00:00:01Z".into(),
                "step-2".into(),
            )
            .is_err()
        );

        let merged = build_task_status_projection(
            &call(r#"{"merge":true,"items":[{"item_id":"a","status":"done"},{"item_id":"b","status":"in_progress","note":null},{"item_id":"c","description":"Step C","status":"todo"}]}"#),
            Some(&initial),
            "msg-2",
            "2026-08-26T00:00:01Z".into(),
            "step-2".into(),
        )
        .unwrap()
        .projection;

        assert_eq!(merged.items.len(), 3);
        assert_eq!(merged.items[0].item_id, "a");
        assert_eq!(merged.items[0].status, TaskStatus::Done);
        assert_eq!(merged.items[0].description, "Step A");
        assert_eq!(merged.items[0].note.as_deref(), Some("n1"));
        assert_eq!(
            merged.items[0].description_source_message_id.as_deref(),
            Some("msg-1")
        );
        assert_eq!(
            merged.items[0].note_source_message_id.as_deref(),
            Some("msg-1")
        );
        assert_eq!(merged.items[0].last_updated_step_id, "step-2");

        assert_eq!(merged.items[1].note, None);
        assert_eq!(merged.items[1].note_source_message_id, None);
        assert_eq!(
            merged.items[1].description_source_message_id.as_deref(),
            Some("msg-1")
        );

        assert_eq!(merged.items[2].item_id, "c");
        assert_eq!(
            merged.items[2].item_id_source_message_id.as_deref(),
            Some("msg-2")
        );
        assert_eq!(
            merged.items[2].description_source_message_id.as_deref(),
            Some("msg-2")
        );

        // Touching only `c` leaves `a` step id untouched.
        let merged2 = build_task_status_projection(
            &call(r#"{"merge":true,"items":[{"item_id":"c","status":"done"}]}"#),
            Some(&merged),
            "msg-3",
            "2026-08-26T00:00:02Z".into(),
            "step-3".into(),
        )
        .unwrap()
        .projection;
        assert_eq!(merged2.items[0].last_updated_step_id, "step-2");
        assert_eq!(merged2.items[2].last_updated_step_id, "step-3");
    }

    #[test]
    fn finalize_rejects_empty_patch_and_non_terminal_items() {
        let terminal = build_task_status_projection(
            &call(r#"{"items":[{"item_id":"a","description":"A","status":"done"}]}"#),
            None,
            "msg-1",
            "2026-08-26T00:00:00Z".into(),
            "step-1".into(),
        )
        .unwrap()
        .projection;

        assert!(
            build_task_status_projection(
                &call(r#"{"merge":true,"finalize":true,"items":[]}"#),
                Some(&terminal),
                "msg-2",
                "2026-08-26T00:00:01Z".into(),
                "step-2".into(),
            )
            .is_err()
        );
        assert!(
            build_task_status_projection(
                &call(r#"{"merge":true,"finalize":true,"items":[{"item_id":"b","description":"B","status":"in_progress"}]}"#),
                Some(&terminal),
                "msg-2",
                "2026-08-26T00:00:01Z".into(),
                "step-2".into(),
            )
            .is_err()
        );
        let ok = build_task_status_projection(
            &call(r#"{"merge":true,"finalize":true,"items":[{"item_id":"a","status":"skipped"}]}"#),
            Some(&terminal),
            "msg-2",
            "2026-08-26T00:00:01Z".into(),
            "step-2".into(),
        )
        .unwrap();
        assert!(ok.finalize);
    }

    #[test]
    fn task_status_is_terminal_matches_spec() {
        assert!(!TaskStatus::Todo.is_terminal());
        assert!(!TaskStatus::InProgress.is_terminal());
        assert!(TaskStatus::Blocked.is_terminal());
        assert!(TaskStatus::Done.is_terminal());
        assert!(TaskStatus::Skipped.is_terminal());
    }
}
