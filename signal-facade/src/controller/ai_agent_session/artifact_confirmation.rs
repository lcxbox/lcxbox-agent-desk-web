//! File review details are only projected in the owner's permission view.
use super::GrantRequestItemDto;
use desk_agent_protocol::computer_use::table::{InlineTable, TableCell};
use desk_diagnose_core::{ai_agent::*, chat::ChatMessage, work_directory};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TableConfirmationDto {
    pub file_name: String,
    pub columns: usize,
    pub rows: usize,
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
struct TableInput {
    file_name: String,
    table: InlineTable,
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

impl GrantRequestItemDto {
    pub(super) fn project_file_review(&mut self, input: String, messages: &[ChatMessage]) {
        match (self.provider_id.as_str(), self.tool_name.as_str()) {
            (
                TEXT_FILE_PROVIDER_ID,
                desk_diagnose_core::provider_preflight::text_file::RESTORE_CHANGES_TOOL,
            ) => {
                self.restore_changes_confirmation =
                    super::restore_changes_confirmation::project(Some(&input));
            }
            (TEXT_FILE_PROVIDER_ID, tool) => {
                self.text_file_confirmation =
                    super::text_file_confirmation::project(tool, Some(&input), messages);
            }
            (FILE_ARTIFACT_PROVIDER_ID, work_directory::TOOL) => {
                if let Ok(args) = serde_json::from_str::<DirectoryInput>(&input) {
                    self.work_directory_confirmation = Some(WorkDirectoryConfirmationDto {
                        path: work_directory::child_path(&args.parent_path, &args.name),
                        purpose: args.purpose,
                    });
                }
            }
            (SPREADSHEET_ARTIFACT_PROVIDER_ID, "create_workbook")
            | (SPREADSHEET_FORMULA_ARTIFACT_PROVIDER_ID, "create_formula_workbook")
            | (WORD_DOCUMENT_PROVIDER_ID, "create_word_report") => {
                let Ok(TableInput { file_name, table }) = serde_json::from_str(&input) else {
                    return;
                };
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
                self.table_confirmation = Some(TableConfirmationDto {
                    file_name,
                    columns: table.columns.len(),
                    rows: table.rows.len(),
                    sample,
                    input_json: input,
                });
            }
            _ => {}
        }
    }
}
