//! Validation and conversion for owner-uploaded conversation text files.
use desk_agent_protocol::{AgentError, AgentErrorKind, data_lineage::DataEnvelope};
use desk_utils::error::DeskErrorCode;

use super::{
    AttachmentMetadata, AttachmentSource, Availability, ContentKind, MAX_UPLOAD_BYTES,
    batch::{MAX_PARTS, PreparedAttachment},
    delivery, utf8_end,
};

pub const MAX_RAW_UPLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_UPLOADS_PER_MESSAGE: usize = MAX_PARTS;
pub const MAX_STAGED_UPLOADS_PER_OWNER: usize = 16;
pub const MAX_FILENAME_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedUpload {
    pub file_name: String,
    pub media_type: String,
    pub content: Vec<u8>,
    pub size_bytes: u64,
    pub line_count: u64,
}

fn upload_error(code: DeskErrorCode, message: impl Into<String>) -> AgentError {
    AgentError {
        kind: AgentErrorKind::InvalidInput,
        message: message.into(),
        retryable: false,
        safe_for_model: true,
        error_code: Some(code.code()),
    }
}

/// Validates raw bytes as plain text (UTF-8 or BOM-prefixed UTF-16 LE/BE),
/// rejects NUL bytes, normalizes to UTF-8 within [`MAX_UPLOAD_BYTES`], and
/// sanitizes the filename and line count.
pub fn prepare_upload(raw_file_name: &str, raw_bytes: &[u8]) -> Result<PreparedUpload, AgentError> {
    if raw_bytes.is_empty() {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            "Uploaded file is empty",
        ));
    }
    if raw_bytes.len() > MAX_RAW_UPLOAD_BYTES {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            format!(
                "Uploaded file exceeds the {} byte raw upload limit",
                MAX_RAW_UPLOAD_BYTES
            ),
        ));
    }

    let utf8 = decode_text_bytes(raw_bytes)?;
    if utf8.is_empty() {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            "Uploaded file has no text content after BOM removal",
        ));
    }
    if utf8.len() > MAX_UPLOAD_BYTES {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            format!(
                "Uploaded text is {} bytes after conversion, exceeding the {} byte limit",
                utf8.len(),
                MAX_UPLOAD_BYTES
            ),
        ));
    }

    let file_name = sanitize_file_name(raw_file_name);
    let media_type = infer_media_type(&file_name).to_owned();
    let line_count = u64::try_from(utf8.split_inclusive('\n').count().max(1)).unwrap_or(u64::MAX);
    let content = utf8.into_bytes();
    let size_bytes = u64::try_from(content.len()).unwrap_or(u64::MAX);

    Ok(PreparedUpload {
        file_name,
        media_type,
        content,
        size_bytes,
        line_count,
    })
}

fn decode_text_bytes(raw: &[u8]) -> Result<String, AgentError> {
    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
    const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
    const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];

    let text = if let Some(rest) = raw.strip_prefix(UTF16_LE_BOM) {
        decode_utf16(rest, false)?
    } else if let Some(rest) = raw.strip_prefix(UTF16_BE_BOM) {
        decode_utf16(rest, true)?
    } else {
        // Check for raw NUL bytes before UTF-8 validation so binary payloads
        // report a binary/unsupported file cleanly.
        if raw.contains(&0) {
            return Err(upload_error(
                DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
                "Binary files are not supported; please save as UTF-8 text",
            ));
        }
        let body = raw.strip_prefix(UTF8_BOM).unwrap_or(raw);
        let s = std::str::from_utf8(body).map_err(|_| {
            upload_error(
                DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
                "Unsupported text encoding; please save the file as UTF-8",
            )
        })?;
        s.to_owned()
    };

    if text.as_bytes().contains(&0) {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
            "Binary files are not supported; please save as UTF-8 text",
        ));
    }
    Ok(text)
}

fn decode_utf16(rest: &[u8], big_endian: bool) -> Result<String, AgentError> {
    if !rest.len().is_multiple_of(2) {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
            "Invalid UTF-16 byte length; please save the file as UTF-8",
        ));
    }
    let (pairs, _) = rest.as_chunks::<2>();
    let units = pairs.iter().copied().map(|pair| {
        if big_endian {
            u16::from_be_bytes(pair)
        } else {
            u16::from_le_bytes(pair)
        }
    });
    let mut out = String::with_capacity(rest.len() / 2);
    for ch in char::decode_utf16(units) {
        let c = ch.map_err(|_| {
            upload_error(
                DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
                "Invalid UTF-16 sequence; please save the file as UTF-8",
            )
        })?;
        out.push(c);
    }
    Ok(out)
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn sanitize_file_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return "upload.txt".to_owned();
    }
    let end = utf8_end(trimmed, MAX_FILENAME_BYTES);
    let sliced = trimmed[..end].trim();
    if sliced.is_empty() {
        "upload.txt".to_owned()
    } else {
        sliced.to_owned()
    }
}

pub fn infer_media_type(file_name: &str) -> &'static str {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("tsv") => "text/tab-separated-values",
        Some("yaml" | "yml") => "application/yaml",
        Some("xml") => "application/xml",
        Some("toml") => "application/toml",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs" | "cjs") => "text/javascript",
        Some("ts" | "mts" | "cts") => "text/typescript",
        Some("py") => "text/x-python",
        Some("rs") => "text/x-rust",
        Some("go") => "text/x-go",
        Some("java") => "text/x-java",
        Some("kt" | "kts") => "text/x-kotlin",
        Some("swift") => "text/x-swift",
        Some("sh" | "bash" | "zsh") => "text/x-shellscript",
        Some("sql") => "application/sql",
        _ => "text/plain",
    }
}

/// Builds a verified [`PreparedAttachment`] bound to `message_envelope` for
/// atomic insertion alongside the owner message.
#[allow(clippy::too_many_arguments)]
pub fn attachment_record(
    upload_id: &str,
    conversation_id: &str,
    actor_id: &str,
    device_id: &str,
    message_id: &str,
    message_envelope: Option<&DataEnvelope>,
    upload: &PreparedUpload,
    now_unix_ms: u64,
) -> Result<PreparedAttachment, AgentError> {
    let source_envelope =
        delivery::projection_envelope(message_envelope, &upload.content, "upload", upload_id)?;
    let metadata = AttachmentMetadata {
        attachment_id: upload_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        actor_id: actor_id.to_owned(),
        device_id: device_id.to_owned(),
        message_id: message_id.to_owned(),
        source: AttachmentSource::OwnerUpload {
            file_name: upload.file_name.clone(),
        },
        part: "upload".to_owned(),
        kind: ContentKind::Text,
        media_type: upload.media_type.clone(),
        original_bytes: upload.size_bytes,
        size_bytes: upload.size_bytes,
        source_truncated: false,
        storage_truncated: false,
        created_at_unix_ms: now_unix_ms,
        last_accessed_at_unix_ms: now_unix_ms,
        availability: Availability::Available,
        image_source: None,
        source_envelope,
    };
    metadata.verify(&upload.content)?;
    Ok(PreparedAttachment {
        metadata,
        content: upload.content.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation_attachment::{MAX_TEXT_BYTES, MAX_UPLOAD_BYTES};

    #[test]
    fn decodes_utf8_and_utf16_boms_and_rejects_binary_or_gbk() {
        let utf8 = prepare_upload("app.log", b"line 1\nline 2\n").unwrap();
        assert_eq!(utf8.file_name, "app.log");
        assert_eq!(utf8.media_type, "text/plain");
        assert_eq!(utf8.line_count, 2);
        assert_eq!(utf8.content, b"line 1\nline 2\n");

        let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
        bom_utf8.extend_from_slice("你好\nworld".as_bytes());
        let parsed = prepare_upload("/var/log/server.json", &bom_utf8).unwrap();
        assert_eq!(parsed.file_name, "server.json");
        assert_eq!(parsed.media_type, "application/json");
        assert_eq!(parsed.line_count, 2);
        assert_eq!(parsed.content, "你好\nworld".as_bytes());

        let mut le = vec![0xFF, 0xFE];
        for unit in "hello\n世界".encode_utf16() {
            le.extend_from_slice(&unit.to_le_bytes());
        }
        let parsed_le = prepare_upload("C:\\temp\\ps.log", &le).unwrap();
        assert_eq!(parsed_le.file_name, "ps.log");
        assert_eq!(parsed_le.content, "hello\n世界".as_bytes());

        let mut be = vec![0xFE, 0xFF];
        for unit in "be-text".encode_utf16() {
            be.extend_from_slice(&unit.to_be_bytes());
        }
        let parsed_be = prepare_upload("notes.md", &be).unwrap();
        assert_eq!(parsed_be.media_type, "text/markdown");
        assert_eq!(parsed_be.content, b"be-text");

        let nul_err = prepare_upload("bin.dat", b"abc\0def").unwrap_err();
        assert_eq!(
            nul_err.error_code,
            Some(DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code())
        );

        // GBK bytes for "中文" (D6 D0 CE C4) fail UTF-8 validation with UTF-8 save hint.
        let gbk_err = prepare_upload("gbk.txt", &[0xD6, 0xD0, 0xCE, 0xC4]).unwrap_err();
        assert_eq!(
            gbk_err.error_code,
            Some(DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code())
        );
        assert!(gbk_err.message.contains("UTF-8"));
    }

    #[test]
    fn enforces_size_limits_and_filename_sanitization() {
        let empty = prepare_upload("empty.txt", b"").unwrap_err();
        assert_eq!(
            empty.error_code,
            Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
        );

        let only_bom = prepare_upload("bom.txt", &[0xEF, 0xBB, 0xBF]).unwrap_err();
        assert_eq!(
            only_bom.error_code,
            Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
        );

        let exact = vec![b'a'; MAX_UPLOAD_BYTES];
        assert!(prepare_upload("exact.log", &exact).is_ok());

        let over = vec![b'a'; MAX_UPLOAD_BYTES + 1];
        let over_err = prepare_upload("over.log", &over).unwrap_err();
        assert_eq!(
            over_err.error_code,
            Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
        );

        // 4 MiB UTF-16 LE ('a' repeated) -> 2,097,151 UTF-8 bytes <= 2 MiB fits.
        let mut big_utf16 = Vec::with_capacity(MAX_RAW_UPLOAD_BYTES);
        big_utf16.extend_from_slice(&[0xFF, 0xFE]);
        for _ in 0..((MAX_RAW_UPLOAD_BYTES - 2) / 2) {
            big_utf16.extend_from_slice(&u16::from(b'a').to_le_bytes());
        }
        assert!(prepare_upload("powershell.log", &big_utf16).is_ok());

        let too_big_raw = vec![b'x'; MAX_RAW_UPLOAD_BYTES + 1];
        assert_eq!(
            prepare_upload("huge.log", &too_big_raw)
                .unwrap_err()
                .error_code,
            Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
        );

        // Filename strips path, control/bidi chars, and truncates on char boundary <= 255 bytes.
        let dirty = format!("dir/sub\\\n\u{202E}{}.txt", "中".repeat(90));
        let sanitized = sanitize_file_name(&dirty);
        assert!(sanitized.len() <= MAX_FILENAME_BYTES);
        assert!(!sanitized.contains('\u{202E}'));
        assert!(!sanitized.contains('/'));
        assert_eq!(sanitize_file_name("dir/\u{202A}\n"), "upload.txt");
    }

    #[test]
    fn verifies_source_tag_and_separate_upload_vs_tool_text_limits() {
        let prepared = prepare_upload("trace.log", b"log line").unwrap();
        let envelope = crate::model_message_labels::model_bound_user_message(
            "m1".into(),
            "see attachment".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "c1".into(),
                connection_revision: 1,
                model_id: "gpt".into(),
                profile_revision: 1,
            },
        )
        .unwrap()
        .data_envelope;
        let record = attachment_record(
            "up1",
            "conv",
            "actor",
            "",
            "m1",
            envelope.as_ref(),
            &prepared,
            100,
        )
        .unwrap();
        assert_eq!(record.metadata.original_bytes, 8);
        assert!(record.metadata.device_id.is_empty());
        let json = serde_json::to_value(&record.metadata).unwrap();
        assert_eq!(json["source"]["origin"], "owner_upload");
        assert_eq!(json["source"]["file_name"], "trace.log");

        // ToolResult remains capped at MAX_TEXT_BYTES while OwnerUpload accepts up to 2 MiB.
        let half_meg = vec![b'x'; MAX_TEXT_BYTES + 100];
        let mut tool_meta = record.metadata.clone();
        tool_meta.source = AttachmentSource::ToolResult {
            tool_call_id: "call-1".into(),
        };
        tool_meta.size_bytes = half_meg.len() as u64;
        tool_meta.original_bytes = half_meg.len() as u64;
        tool_meta.source_envelope = None;
        assert!(tool_meta.verify(&half_meg).is_err());
    }
}
