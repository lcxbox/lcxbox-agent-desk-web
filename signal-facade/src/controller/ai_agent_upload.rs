use base64::{Engine as _, engine::general_purpose::STANDARD};
use desk_diagnose_core::conversation_attachment::upload::{
    MAX_RAW_UPLOAD_BYTES, MAX_STAGED_UPLOADS_PER_OWNER, PreparedUpload, prepare_upload,
};
use desk_utils::error::DeskErrorCode;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Base64 length ceiling corresponding to [`MAX_RAW_UPLOAD_BYTES`] (4 MiB).
pub const MAX_UPLOAD_BASE64_BYTES: usize = MAX_RAW_UPLOAD_BYTES.div_ceil(3) * 4;

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UploadAgentFile {
    pub file_name: String,
    pub content_base64: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AgentUploadDto {
    pub upload_id: String,
    pub kind: String,
    pub file_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteAgentUploads {
    pub upload_ids: Vec<String>,
}

/// Decodes and validates an owner text upload before persisting it to staging.
pub fn decode_and_prepare_upload(
    request: &UploadAgentFile,
) -> Result<PreparedUpload, (DeskErrorCode, String)> {
    if request.content_base64.len() > MAX_UPLOAD_BASE64_BYTES {
        return Err((
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            format!(
                "Uploaded file exceeds the {} byte raw upload limit",
                MAX_RAW_UPLOAD_BYTES
            ),
        ));
    }
    let raw_bytes = STANDARD.decode(&request.content_base64).map_err(|_| {
        (
            DeskErrorCode::INVALID_PARAMS,
            "Invalid base64 upload content".to_owned(),
        )
    })?;
    prepare_upload(&request.file_name, &raw_bytes).map_err(|err| {
        let code = err
            .error_code
            .map(DeskErrorCode::from_wire)
            .unwrap_or(DeskErrorCode::AI_UPLOAD_UNSUPPORTED);
        (code, err.message)
    })
}

/// Validates a staged-upload delete batch (1 to 16 non-empty IDs).
pub fn validate_delete_uploads(
    request: &DeleteAgentUploads,
) -> Result<(), (DeskErrorCode, String)> {
    if request.upload_ids.is_empty()
        || request.upload_ids.len() > MAX_STAGED_UPLOADS_PER_OWNER
        || request
            .upload_ids
            .iter()
            .any(|id| id.is_empty() || id.len() > 64)
    {
        return Err((
            DeskErrorCode::INVALID_PARAMS,
            "Invalid upload selection".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_and_prepare_enforces_base64_budget_and_text_validation() {
        let ok = decode_and_prepare_upload(&UploadAgentFile {
            file_name: "app.log".into(),
            content_base64: STANDARD.encode("hello\nworld"),
        })
        .unwrap();
        assert_eq!(ok.file_name, "app.log");
        assert_eq!(ok.line_count, Some(2));

        let oversized = UploadAgentFile {
            file_name: "big.log".into(),
            content_base64: "A".repeat(MAX_UPLOAD_BASE64_BYTES + 1),
        };
        let (code, _) = decode_and_prepare_upload(&oversized).unwrap_err();
        assert_eq!(code, DeskErrorCode::AI_UPLOAD_TOO_LARGE);

        let binary = UploadAgentFile {
            file_name: "bin.dat".into(),
            content_base64: STANDARD.encode([0_u8, 1, 2]),
        };
        let (code, _) = decode_and_prepare_upload(&binary).unwrap_err();
        assert_eq!(code, DeskErrorCode::AI_UPLOAD_UNSUPPORTED);

        assert!(validate_delete_uploads(&DeleteAgentUploads { upload_ids: vec![] }).is_err());
        assert!(
            validate_delete_uploads(&DeleteAgentUploads {
                upload_ids: vec!["id-1".into()]
            })
            .is_ok()
        );
    }
}
