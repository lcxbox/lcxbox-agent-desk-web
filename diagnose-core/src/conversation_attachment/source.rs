//! Producer-side format and size checks, before transport or attachment writes.
use desk_agent_protocol::{AgentError, AgentErrorKind, OperationOutput, ReadContextOutput};

use super::{MAX_JSON_BYTES, MAX_UI_JSON_BYTES};

/// Borrow metadata without serializing or copying the owner-only PNG payload.
fn preview_metadata(
    output: &desk_agent_protocol::document_conversion::DocumentPreviewOutput,
) -> serde_json::Value {
    serde_json::json!({"ReadContext": {"DocumentPreview": {
        "preview_id": output.preview_id,
        "source_digest_sha256": output.source_digest_sha256,
        "page_count": output.page_count,
        "template_version": output.template_version,
        "font_set_sha256": output.font_set_sha256,
        "engine": output.engine,
        "warnings": output.warnings,
        "first_page": output.first_page.as_ref().map(|page| serde_json::json!({
            "preview_id": page.preview_id, "page": page.page,
            "page_count": page.page_count, "width": page.width, "height": page.height,
            "pixels_per_point_milli": page.pixels_per_point_milli,
        })),
    }}})
}

/// Exhaustive by design: every new source must explicitly choose its contract.
/// A transport JSON envelope does not make an image or text body a JSON result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    Json,
    FileText,
    TerminalText,
    Image,
    Command,
}

pub fn source_format(output: &OperationOutput) -> SourceFormat {
    match output {
        OperationOutput::Exec(_) => SourceFormat::Command,
        OperationOutput::ReadContext(output) => match output {
            ReadContextOutput::FileContentRead(_) => SourceFormat::FileText,
            ReadContextOutput::TerminalOutputInspect(_) => SourceFormat::TerminalText,
            ReadContextOutput::ScreenCaptureCurrent(_) => SourceFormat::Image,
            ReadContextOutput::DocumentPreviewPage(_) => SourceFormat::Image,
            ReadContextOutput::SystemInfo(_)
            | ReadContextOutput::ProcessList(_)
            | ReadContextOutput::NetworkPorts(_)
            | ReadContextOutput::ServiceStatus(_)
            | ReadContextOutput::ContainerList(_)
            | ReadContextOutput::ContainerInspect(_)
            | ReadContextOutput::ContainerLogs(_)
            | ReadContextOutput::DesktopSessionInspect(_)
            | ReadContextOutput::DesktopUiInspect(_)
            | ReadContextOutput::DesktopUiWaitUnmatched(_)
            | ReadContextOutput::SpreadsheetCopyInspect(_)
            | ReadContextOutput::DocumentCopyInspect(_)
            | ReadContextOutput::PresentationCopyInspect(_)
            | ReadContextOutput::SpreadsheetLiveInspect(_)
            | ReadContextOutput::DocumentLiveInspect(_)
            | ReadContextOutput::PresentationLiveInspect(_)
            | ReadContextOutput::FileMetadataInspect(_)
            | ReadContextOutput::TerminalOutputSelected(_)
            | ReadContextOutput::FileDirectoryResolve(_)
            | ReadContextOutput::FileContentSearch(_)
            | ReadContextOutput::SpreadsheetFileInspect(_)
            | ReadContextOutput::SpreadsheetMergePreview(_)
            | ReadContextOutput::ApplicationList(_)
            | ReadContextOutput::ApplicationLaunchResolve(_)
            | ReadContextOutput::DocumentPreview(_) => SourceFormat::Json,
        },
    }
}

pub(super) fn validate_json_size(output: &OperationOutput, bytes: usize) -> Result<(), AgentError> {
    let limit = match output {
        OperationOutput::ReadContext(ReadContextOutput::DesktopUiInspect(_)) => MAX_UI_JSON_BYTES,
        _ => MAX_JSON_BYTES,
    };
    if bytes > limit {
        return Err(AgentError {
            kind: AgentErrorKind::OutputLimitExceeded,
            message: format!(
                "JSON result exceeds {limit} UTF-8 bytes. No partial JSON was returned. Narrow the source tool's supported search, root, range or count parameters. Do not repeat a side-effecting action to obtain a smaller result."
            ),
            retryable: false,
            safe_for_model: true,
            error_code: None,
        });
    }
    Ok(())
}

/// Count the full typed result, including escaping and wrapper keys.
/// Source capture and authorization ceilings remain independently enforced.
pub fn validate_output(output: &OperationOutput) -> Result<(), AgentError> {
    match source_format(output) {
        SourceFormat::Json => {
            let bytes = match output {
                OperationOutput::ReadContext(ReadContextOutput::DocumentPreview(preview)) => {
                    serde_json::to_vec(&preview_metadata(preview))
                }
                _ => serde_json::to_vec(output),
            }
            .map_err(|_| AgentError {
                kind: AgentErrorKind::Internal,
                message: "Unable to encode the typed tool result".into(),
                retryable: false,
                safe_for_model: false,
                error_code: None,
            })?;
            validate_json_size(output, bytes.len())
        }
        SourceFormat::FileText
        | SourceFormat::TerminalText
        | SourceFormat::Image
        | SourceFormat::Command => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use desk_agent_protocol::{ContainerInspectOutput, ExecOutput, ExecOutputStreams};

    #[test]
    fn preview_png_is_independent_but_page_and_descriptor_metadata_remain_bounded() {
        use desk_agent_protocol::document_conversion::{
            DocumentPreviewOutput, DocumentPreviewPageOutput,
        };
        let mut preview = DocumentPreviewOutput {
            preview_id: "pv".into(),
            source_digest_sha256: "a".repeat(64),
            page_count: 1,
            template_version: "1".into(),
            font_set_sha256: "b".repeat(64),
            engine: "test".into(),
            warnings: vec![],
            first_page: Some(DocumentPreviewPageOutput {
                preview_id: "pv".into(),
                page: 1,
                page_count: 1,
                png: vec![255; 100_000],
                width: 800,
                height: 600,
                pixels_per_point_milli: 1000,
            }),
        };
        assert_eq!(
            preview_metadata(&preview)["ReadContext"]["DocumentPreview"]["first_page"]["width"],
            800
        );
        assert!(
            serde_json::to_vec(&preview_metadata(&preview))
                .unwrap()
                .len()
                < MAX_JSON_BYTES
        );
        validate_output(&OperationOutput::ReadContext(
            ReadContextOutput::DocumentPreview(preview.clone()),
        ))
        .unwrap();
        preview.engine = "x".repeat(MAX_JSON_BYTES);
        assert_eq!(
            validate_output(&OperationOutput::ReadContext(
                ReadContextOutput::DocumentPreview(preview)
            ))
            .unwrap_err()
            .kind,
            AgentErrorKind::OutputLimitExceeded
        );
    }

    #[test]
    fn final_json_boundary_counts_wrappers_and_escaping() {
        let mut output = OperationOutput::ReadContext(ReadContextOutput::ContainerInspect(
            ContainerInspectOutput {
                container_id: "id".into(),
                details_json: "{}".into(),
                redactions: vec![],
                truncated: false,
            },
        ));
        let overhead = serde_json::to_vec(&output).unwrap().len();
        let OperationOutput::ReadContext(ReadContextOutput::ContainerInspect(ref mut body)) =
            output
        else {
            unreachable!()
        };
        body.details_json = format!("{{{}}}", " ".repeat(MAX_JSON_BYTES - overhead));
        assert_eq!(serde_json::to_vec(&output).unwrap().len(), MAX_JSON_BYTES);
        validate_output(&output).unwrap();
        let OperationOutput::ReadContext(ReadContextOutput::ContainerInspect(ref mut body)) =
            output
        else {
            unreachable!()
        };
        body.details_json.push(' ');
        assert_eq!(
            validate_output(&output).unwrap_err().kind,
            AgentErrorKind::OutputLimitExceeded
        );
    }

    #[test]
    fn command_text_is_not_reclassified_by_json_looking_contents() {
        let output = OperationOutput::Exec(ExecOutput {
            started: true,
            termination_signal: None,
            failure: None,
            diagnostics: vec![],
            exit_code: Some(0),
            duration_ms: 1,
            redactions: vec![],
            streams: ExecOutputStreams::Split {
                stdout: format!("{{\"data\":\"{}\"}}", "x".repeat(40000)),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_total_bytes: 0,
                stderr_total_bytes: 0,
            },
            file_changes: None,
        });
        assert_eq!(source_format(&output), SourceFormat::Command);
        validate_output(&output).unwrap();
    }
}
