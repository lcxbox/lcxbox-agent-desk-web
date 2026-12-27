//! Owner and AI review of exact text updates and deletions.
use super::*;
use desk_agent_protocol::computer_use::TextFileMutationOperation;

/// Owner/AI review of one exact text mutation input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChangeReview {
    pub file_name: String,
    pub operation: TextFileMutationOperation,
    /// Result whose verified file version is used.
    pub source_result_call_id: String,
    /// Version an update or deletion requires.
    pub expected_sha256: Option<String>,
    pub change: Option<TextFileChange>,
}

impl TextChangeReview {
    /// Model view for the approval reviewer: the per-file change without
    /// result IDs or digests.
    pub fn projection(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "file_name": self.file_name,
            "operation": self.operation,
        });
        match &self.change {
            Some(TextFileChange::Edit { edits }) => value["edits"] = serde_json::json!(edits),
            Some(TextFileChange::Write { content_utf8 }) => {
                value["write_bytes"] = serde_json::json!(content_utf8.len());
                value["content_utf8"] = serde_json::json!(content_utf8);
            }
            None => {}
        }
        value
    }
}

fn valid_change(change: &TextFileChange) -> bool {
    let text = |value: &str| value.len() <= MAX_TEXT_CHANGE_FIELD_BYTES && !value.contains('\0');
    match change {
        TextFileChange::Write { content_utf8 } => text(content_utf8),
        TextFileChange::Edit { edits } => {
            (1..=MAX_TEXT_EDITS).contains(&edits.len())
                && edits.iter().all(|edit| {
                    !edit.old_text.is_empty() && text(&edit.old_text) && text(&edit.new_text)
                })
        }
    }
}

/// Review of a persisted canonical exact input against this conversation's
/// immutable results. `None` means the input is not reviewable and must not
/// be approved. This never authorizes; dispatch revalidates everything.
pub fn review_exact_input(
    tool: &str,
    canonical: Option<&str>,
    history: &[crate::chat::ChatMessage],
) -> Option<TextChangeReview> {
    let canonical = canonical
        .filter(|text| text.len() <= crate::dynamic_run::MAX_PERMISSION_EXACT_INPUT_BYTES)?;
    let (operation, id, expected_sha256, change) = match tool {
        crate::tool_names::FILE_UPDATE_TEXT => {
            let args: UpdateArgs = serde_json::from_str(canonical).ok()?;
            if !valid_change(&args.change) {
                return None;
            }
            (
                TextFileMutationOperation::Update,
                args.file_result_call_id,
                args.expected_sha256,
                Some(args.change),
            )
        }
        crate::tool_names::FILE_DELETE_TEXT => {
            let args: DeleteArgs = serde_json::from_str(canonical).ok()?;
            (
                TextFileMutationOperation::Delete,
                args.file_result_call_id,
                args.expected_sha256,
                None,
            )
        }
        _ => return None,
    };
    let evidence = resolve_file_result_from_history(history, &id, 0).ok()?;
    let file_name = evidence.file_name();
    if file_name.is_empty()
        || file_name.len() > 512
        || file_name.chars().any(char::is_control)
        || evidence.sha256() != expected_sha256
    {
        return None;
    }
    Some(TextChangeReview {
        file_name: file_name.into(),
        operation,
        source_result_call_id: id,
        expected_sha256: Some(expected_sha256),
        change,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn text_review_resolves_the_verified_file_and_projects_only_its_edit() {
        let mut session = crate::file_model_input::tests::metadata_session(&["notes.txt"], false);
        let file = ObjectRef {
            token: "file".into(),
            snapshot_id: "version".into(),
            object_kind: ObjectKind::File,
        };
        crate::file_handles::tests::read(&mut session, "read-call", "old", &file);
        let edits = json!([{"old_text":"old","new_text":"new","replace_all":false}]);
        let input=json!({"directory_request_id":"directory","file_result_call_id":"read-call","expected_sha256":format!("{:x}",Sha256::digest(b"old")),"change":{"kind":"edit","edits":edits}}).to_string();
        let projection = review_exact_input(
            crate::tool_names::FILE_UPDATE_TEXT,
            Some(&input),
            &session.conversation,
        )
        .unwrap()
        .projection();
        assert_eq!(
            projection,
            json!({"file_name":"notes.txt","operation":"update","edits":edits})
        );
        assert!(
            review_exact_input(crate::tool_names::FILE_UPDATE_TEXT, Some(&input), &[]).is_none()
        );
    }
}
