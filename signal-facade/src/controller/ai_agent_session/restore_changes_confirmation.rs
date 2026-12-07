//! Owner projection of the frozen entries an approved restore may change.
use desk_agent_protocol::exec::{ExecFileChangeKind, RestoreAuthorizationSource};
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreChangesConfirmationDto {
    pub source_result_call_id: String,
    pub file_count: usize,
    pub files: Vec<RestoreChangeFileDto>,
    pub one_shot: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreChangeFileDto {
    pub root_label: String,
    pub authorization_source: RestoreAuthorizationSource,
    pub path: String,
    pub action: String,
    pub overwrite: bool,
    pub read_call_id: Option<String>,
    pub expected_sha256: Option<String>,
}

pub(super) fn project(canonical: Option<&str>) -> Option<RestoreChangesConfirmationDto> {
    let review =
        desk_diagnose_core::provider_preflight::text_file::review_restore_input(canonical)?;
    let file_count = review.entries.len();
    let files = review
        .files()
        .map(|(entry, root)| {
            let action = match entry.inverse_kind() {
                ExecFileChangeKind::Added => "recreate",
                ExecFileChangeKind::Modified => "rewrite_previous",
                ExecFileChangeKind::Deleted => "delete",
            }
            .to_owned();
            let overwrite = entry.overwrite.is_some();
            let (read_call_id, expected_sha256) = entry
                .overwrite
                .as_ref()
                .map(|read| (read.read_call_id.clone(), read.sha256.clone()))
                .unzip();
            RestoreChangeFileDto {
                root_label: root.into(),
                authorization_source: entry.authorization_source,
                path: entry.rel_path.clone(),
                action,
                overwrite,
                read_call_id,
                expected_sha256,
            }
        })
        .collect();
    Some(RestoreChangesConfirmationDto {
        source_result_call_id: review.source_result_call_id,
        file_count,
        files,
        one_shot: true,
    })
}
