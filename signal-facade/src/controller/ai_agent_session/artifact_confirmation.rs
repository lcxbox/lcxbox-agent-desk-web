//! File review details are only projected in the owner's permission view.
use super::GrantRequestItemDto;
use desk_agent_protocol::computer_use::table::{InlineTable, TableCell};
use desk_agent_protocol::tool_names;
use desk_diagnose_core::{
    ai_agent::*,
    chat::{ChatMessage, ChatRole},
    work_directory,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FormulaCellSummaryDto {
    pub target_cell: String,
    pub formula: String,
    pub locale: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TableConfirmationDto {
    pub file_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub formula_cell: Option<FormulaCellSummaryDto>,
    pub columns: Option<usize>,
    pub rows: Option<usize>,
    /// Heading row followed by at most three data rows.
    pub sample: Vec<Vec<String>>,
    pub input_json: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkDirectoryConfirmationDto {
    pub path: String,
    pub purpose: String,
}

#[derive(Deserialize)]
struct FormulaCellInput {
    target_cell: String,
    formula: String,
    locale: String,
}

#[derive(Deserialize)]
struct TableInput {
    file_name: String,
    #[serde(default)]
    table: Option<InlineTable>,
    #[serde(default)]
    preview_id: Option<String>,
    #[serde(default)]
    formula_cell: Option<FormulaCellInput>,
}

#[derive(Deserialize)]
struct DirectoryInput {
    parent_path: String,
    name: String,
    purpose: String,
}

fn sample_text(value: &str) -> String {
    let mut chars = value.chars();
    let mut sample: String = chars.by_ref().take(63).collect();
    if let Some(last) = chars.next() {
        sample.push(if chars.next().is_some() { '…' } else { last });
    }
    sample
}

fn extract_merge_preview(
    value: &Value,
    preview_id: &str,
) -> Option<(usize, usize, Vec<Vec<String>>)> {
    let obj = value.as_object()?;
    if obj.get("preview_id").and_then(Value::as_str) == Some(preview_id) {
        let columns = obj.get("columns")?.as_array()?;
        let rows = obj.get("rows")?.as_array()?;
        let mut sample = vec![
            columns
                .iter()
                .take(4)
                .filter_map(Value::as_str)
                .map(sample_text)
                .collect(),
        ];
        sample.extend(rows.iter().take(3).filter_map(|row| {
            let cells = row.as_array()?;
            Some(
                cells
                    .iter()
                    .take(4)
                    .map(|cell| {
                        cell.as_str()
                            .map(sample_text)
                            .unwrap_or_else(|| sample_text(&cell.to_string()))
                    })
                    .collect(),
            )
        }));
        return Some((columns.len(), rows.len(), sample));
    }
    for nested in obj.values() {
        if let Some(found) = extract_merge_preview(nested, preview_id) {
            return Some(found);
        }
    }
    None
}

fn resolve_merge_preview(
    preview_id: &str,
    messages: &[ChatMessage],
) -> Option<(usize, usize, Vec<Vec<String>>)> {
    for message in messages.iter().rev() {
        if message.role != ChatRole::Tool || message.tool_ok != Some(true) {
            continue;
        }
        let is_merge_preview = message.data_envelope.as_ref().is_some_and(|env| {
            env.provenance.source_tool_name == tool_names::SPREADSHEET_PREVIEW_MERGE
        });
        if !is_merge_preview {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&message.text) else {
            continue;
        };
        if let Some(found) = extract_merge_preview(&value, preview_id) {
            return Some(found);
        }
    }
    None
}

impl GrantRequestItemDto {
    pub(super) fn project_file_review(&mut self, input: String, messages: &[ChatMessage]) {
        match (self.provider_id.as_str(), self.tool_name.as_str()) {
            (TEXT_FILE_PROVIDER_ID, desk_agent_protocol::tool_names::FILE_RESTORE_CHANGES) => {
                self.restore_changes_confirmation =
                    super::restore_changes_confirmation::project(Some(&input));
            }
            (TEXT_FILE_PROVIDER_ID, tool) => {
                self.text_file_confirmation =
                    super::text_file_confirmation::project(tool, Some(&input), messages);
            }
            (WORK_DIRECTORY_PROVIDER_ID, desk_agent_protocol::tool_names::DIRECTORY_CREATE) => {
                if let Ok(args) = serde_json::from_str::<DirectoryInput>(&input) {
                    self.work_directory_confirmation = Some(WorkDirectoryConfirmationDto {
                        path: work_directory::child_path(&args.parent_path, &args.name),
                        purpose: args.purpose,
                    });
                }
            }
            (SPREADSHEET_ARTIFACT_PROVIDER_ID, tool_names::SPREADSHEET_CREATE_FILE)
            | (WORD_DOCUMENT_PROVIDER_ID, tool_names::DOCUMENT_CREATE_REPORT) => {
                let Ok(TableInput {
                    file_name,
                    table,
                    preview_id,
                    formula_cell,
                }) = serde_json::from_str::<TableInput>(&input)
                else {
                    return;
                };
                let (columns, rows, sample) = match table {
                    Some(table) => {
                        let mut sample = vec![
                            table
                                .columns
                                .iter()
                                .take(4)
                                .map(|s| sample_text(s))
                                .collect(),
                        ];
                        sample.extend(table.rows.iter().take(3).map(|row| {
                            row.iter()
                                .take(4)
                                .map(|cell| match cell {
                                    TableCell::Text(text) => sample_text(text),
                                    TableCell::Integer(value) => value.to_string(),
                                    TableCell::Decimal { decimal } => decimal.clone(),
                                    TableCell::Blank => String::new(),
                                })
                                .collect()
                        }));
                        (Some(table.columns.len()), Some(table.rows.len()), sample)
                    }
                    None => match preview_id.as_deref() {
                        Some(id) => match resolve_merge_preview(id, messages) {
                            Some((cols, rws, sample)) => (Some(cols), Some(rws), sample),
                            None => (None, None, Vec::new()),
                        },
                        None => return,
                    },
                };
                self.table_confirmation = Some(TableConfirmationDto {
                    file_name,
                    preview_id,
                    formula_cell: formula_cell.map(|cell| FormulaCellSummaryDto {
                        target_cell: cell.target_cell,
                        formula: cell.formula,
                        locale: cell.locale,
                    }),
                    columns,
                    rows,
                    sample,
                    input_json: input,
                });
            }
            _ => {}
        }
    }
}
