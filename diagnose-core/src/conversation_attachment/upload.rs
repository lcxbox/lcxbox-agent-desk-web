//! Validation and conversion for owner-uploaded conversation text and image files.
use base64::Engine as _;
use desk_agent_protocol::{AgentError, AgentErrorKind, data_lineage::DataEnvelope};
use desk_utils::error::DeskErrorCode;

use super::{
    AttachmentMetadata, AttachmentSource, Availability, ContentKind, MAX_UPLOAD_BYTES,
    batch::{MAX_PARTS, PreparedAttachment},
    delivery, utf8_end,
};
use crate::image_input::MAX_IMAGE_DECODED_BYTES;

pub const MAX_RAW_UPLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_UPLOADS_PER_MESSAGE: usize = MAX_PARTS;
pub const MAX_STAGED_UPLOADS_PER_OWNER: usize = 16;
pub const MAX_FILENAME_BYTES: usize = 255;
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedUpload {
    pub file_name: String,
    pub kind: ContentKind,
    pub media_type: String,
    pub content: Vec<u8>,
    pub size_bytes: u64,
    pub line_count: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageMagic {
    Jpeg,
    Png,
    Webp,
}

impl ImageMagic {
    fn media_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }

    fn default_file_name(self) -> &'static str {
        match self {
            Self::Jpeg => "image.jpg",
            Self::Png => "image.png",
            Self::Webp => "image.webp",
        }
    }
}

fn detect_image_magic(raw: &[u8]) -> Option<ImageMagic> {
    if raw.len() >= 3 && raw[0] == 0xFF && raw[1] == 0xD8 && raw[2] == 0xFF {
        Some(ImageMagic::Jpeg)
    } else if raw.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(ImageMagic::Png)
    } else if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        Some(ImageMagic::Webp)
    } else {
        None
    }
}

fn valid_dimension(value: u32) -> bool {
    (1..=MAX_IMAGE_DIMENSION).contains(&value)
}

pub fn parse_jpeg_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 4 || raw[0] != 0xFF || raw[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos < raw.len() {
        if raw[pos] != 0xFF {
            return None;
        }
        while pos < raw.len() && raw[pos] == 0xFF {
            pos += 1;
        }
        if pos >= raw.len() {
            return None;
        }
        let marker = raw[pos];
        pos += 1;
        match marker {
            0x01 | 0xD0..=0xD7 | 0xD8 => continue,
            0xD9 | 0xDA => return None,
            _ => {}
        }
        let len_bytes = raw.get(pos..pos.checked_add(2)?)?;
        let seg_len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
        if seg_len < 2 {
            return None;
        }
        let seg_end = pos.checked_add(seg_len)?;
        let seg = raw.get(pos..seg_end)?;
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) {
            if seg.len() < 7 {
                return None;
            }
            let height = u32::from(u16::from_be_bytes([seg[3], seg[4]]));
            let width = u32::from(u16::from_be_bytes([seg[5], seg[6]]));
            return (valid_dimension(width) && valid_dimension(height)).then_some((width, height));
        }
        pos = seg_end;
    }
    None
}

fn parse_png_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    let header = raw.get(8..24)?;
    let ihdr_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if ihdr_len < 13 || &header[4..8] != b"IHDR" {
        return None;
    }
    let chunk_end = 16usize.checked_add(ihdr_len)?;
    if chunk_end > raw.len() {
        return None;
    }
    let width = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let height = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
    (valid_dimension(width) && valid_dimension(height)).then_some((width, height))
}

fn parse_webp_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 12 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12usize;
    while let Some(chunk_hdr) = raw.get(pos..pos.checked_add(8)?) {
        let fourcc = &chunk_hdr[0..4];
        let chunk_size =
            u32::from_le_bytes([chunk_hdr[4], chunk_hdr[5], chunk_hdr[6], chunk_hdr[7]]) as usize;
        let data_start = pos.checked_add(8)?;
        let data_end = data_start.checked_add(chunk_size)?;
        let data = raw.get(data_start..data_end)?;
        let dims = match fourcc {
            b"VP8X" if data.len() >= 10 => {
                let width = 1u32.checked_add(u32::from_le_bytes([data[4], data[5], data[6], 0]))?;
                let height =
                    1u32.checked_add(u32::from_le_bytes([data[7], data[8], data[9], 0]))?;
                Some((width, height))
            }
            b"VP8L" if data.len() >= 5 && data[0] == 0x2F => {
                let bits = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                let width = 1 + (bits & 0x3FFF);
                let height = 1 + ((bits >> 14) & 0x3FFF);
                Some((width, height))
            }
            b"VP8 " if data.len() >= 10 => {
                if (data[0] & 0x01) != 0 || data[3] != 0x9D || data[4] != 0x01 || data[5] != 0x2A {
                    return None;
                }
                let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3FFF);
                let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3FFF);
                Some((width, height))
            }
            _ => None,
        };
        if let Some((width, height)) = dims {
            return (valid_dimension(width) && valid_dimension(height)).then_some((width, height));
        }
        // RIFF chunks are padded to an even byte boundary.
        pos = data_end.checked_add(chunk_size & 1)?;
    }
    None
}

fn parse_image_dimensions(magic: ImageMagic, raw: &[u8]) -> Option<(u32, u32)> {
    match magic {
        ImageMagic::Jpeg => parse_jpeg_dimensions(raw),
        ImageMagic::Png => parse_png_dimensions(raw),
        ImageMagic::Webp => parse_webp_dimensions(raw),
    }
}

/// Encodes validated image bytes as a canonical `data:<media_type>;base64,...` URL.
pub fn format_image_data_url(media_type: &str, pixels: &[u8]) -> String {
    format!(
        "data:{media_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(pixels)
    )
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

/// Validates raw bytes as either a supported image (JPEG/PNG/WebP identified
/// strictly by magic bytes with valid dimensions within [`MAX_IMAGE_DECODED_BYTES`])
/// or plain text (UTF-8 or BOM-prefixed UTF-16 LE/BE within [`MAX_UPLOAD_BYTES`]).
pub fn prepare_upload(raw_file_name: &str, raw_bytes: &[u8]) -> Result<PreparedUpload, AgentError> {
    if raw_bytes.is_empty() {
        return Err(upload_error(
            DeskErrorCode::AI_UPLOAD_TOO_LARGE,
            "Uploaded file is empty",
        ));
    }

    if let Some(magic) = detect_image_magic(raw_bytes) {
        if raw_bytes.len() > MAX_IMAGE_DECODED_BYTES {
            return Err(upload_error(
                DeskErrorCode::AI_UPLOAD_TOO_LARGE,
                format!(
                    "Uploaded image is {} bytes, exceeding the {} byte limit",
                    raw_bytes.len(),
                    MAX_IMAGE_DECODED_BYTES
                ),
            ));
        }
        let Some((width, height)) = parse_image_dimensions(magic, raw_bytes) else {
            return Err(upload_error(
                DeskErrorCode::AI_UPLOAD_UNSUPPORTED,
                "Uploaded image header is invalid or dimensions are out of range",
            ));
        };
        let file_name = sanitize_file_name_with_default(raw_file_name, magic.default_file_name());
        let size_bytes = u64::try_from(raw_bytes.len()).unwrap_or(u64::MAX);
        return Ok(PreparedUpload {
            file_name,
            kind: ContentKind::Image,
            media_type: magic.media_type().to_owned(),
            content: raw_bytes.to_vec(),
            size_bytes,
            line_count: None,
            width: Some(width),
            height: Some(height),
        });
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
        kind: ContentKind::Text,
        media_type,
        content,
        size_bytes,
        line_count: Some(line_count),
        width: None,
        height: None,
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
    sanitize_file_name_with_default(raw, "upload.txt")
}

pub fn sanitize_file_name_with_default(raw: &str, default_name: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .collect::<String>();
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return default_name.to_owned();
    }
    let end = utf8_end(trimmed, MAX_FILENAME_BYTES);
    let sliced = trimmed[..end].trim();
    if sliced.is_empty() {
        default_name.to_owned()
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
        kind: upload.kind,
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
        assert_eq!(utf8.kind, ContentKind::Text);
        assert_eq!(utf8.media_type, "text/plain");
        assert_eq!(utf8.line_count, Some(2));
        assert_eq!(utf8.width, None);
        assert_eq!(utf8.height, None);
        assert_eq!(utf8.content, b"line 1\nline 2\n");

        let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
        bom_utf8.extend_from_slice("你好\nworld".as_bytes());
        let parsed = prepare_upload("/var/log/server.json", &bom_utf8).unwrap();
        assert_eq!(parsed.file_name, "server.json");
        assert_eq!(parsed.media_type, "application/json");
        assert_eq!(parsed.line_count, Some(2));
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

    fn make_png(width: u32, height: u32, total_len: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(total_len.max(33));
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes.extend_from_slice(&[0; 4]);
        if bytes.len() < total_len {
            bytes.resize(total_len, 0);
        }
        bytes
    }

    fn make_jpeg(sof_marker: u8, width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8];
        // APP0 segment to skip before SOF.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        // Fill bytes + standalone RST0 marker.
        bytes.extend_from_slice(&[0xFF, 0xFF, 0xD0]);
        // SOF segment (length 11: 2 len + 1 precision + 2 H + 2 W + 1 components + 3 comp).
        bytes.extend_from_slice(&[0xFF, sof_marker, 0x00, 0x0B, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    fn make_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let w = (width - 1).to_le_bytes();
        let h = (height - 1).to_le_bytes();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8X");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0, w[0], w[1], w[2], h[0], h[1], h[2]]);
        bytes
    }

    fn make_webp_vp8l(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&18u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8L");
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.push(0x2F);
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.push(0);
        bytes
    }

    fn make_webp_vp8(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8 ");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A]);
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes
    }

    #[test]
    fn parses_png_jpeg_webp_and_enforces_magic_bounds_and_defaults() {
        // Fake .txt extension still detects PNG strictly from magic bytes.
        let png = make_png(640, 480, 128);
        let parsed_png = prepare_upload("renamed.txt", &png).unwrap();
        assert_eq!(parsed_png.kind, ContentKind::Image);
        assert_eq!(parsed_png.media_type, "image/png");
        assert_eq!(parsed_png.width, Some(640));
        assert_eq!(parsed_png.height, Some(480));
        assert_eq!(parsed_png.line_count, None);

        // Empty filename defaults by magic type.
        assert_eq!(prepare_upload("", &png).unwrap().file_name, "image.png");
        let jpeg_sof0 = make_jpeg(0xC0, 800, 600);
        let parsed_jpg0 = prepare_upload("", &jpeg_sof0).unwrap();
        assert_eq!(parsed_jpg0.file_name, "image.jpg");
        assert_eq!(parsed_jpg0.media_type, "image/jpeg");
        assert_eq!(
            (parsed_jpg0.width, parsed_jpg0.height),
            (Some(800), Some(600))
        );

        let jpeg_sof2 = make_jpeg(0xC2, 1024, 768);
        let parsed_jpg2 = prepare_upload("photo.jpeg", &jpeg_sof2).unwrap();
        assert_eq!(
            (parsed_jpg2.width, parsed_jpg2.height),
            (Some(1024), Some(768))
        );

        let vp8x = make_webp_vp8x(1920, 1080);
        let parsed_vp8x = prepare_upload("", &vp8x).unwrap();
        assert_eq!(parsed_vp8x.file_name, "image.webp");
        assert_eq!(parsed_vp8x.media_type, "image/webp");
        assert_eq!(
            (parsed_vp8x.width, parsed_vp8x.height),
            (Some(1920), Some(1080))
        );

        let vp8l = make_webp_vp8l(320, 240);
        let parsed_vp8l = prepare_upload("lossless.webp", &vp8l).unwrap();
        assert_eq!(
            (parsed_vp8l.width, parsed_vp8l.height),
            (Some(320), Some(240))
        );

        let vp8 = make_webp_vp8(512, 256);
        let parsed_vp8 = prepare_upload("lossy.webp", &vp8).unwrap();
        assert_eq!(
            (parsed_vp8.width, parsed_vp8.height),
            (Some(512), Some(256))
        );

        // Exact 400_000 B allowed, 400_001 B rejected.
        let exact = make_png(100, 100, MAX_IMAGE_DECODED_BYTES);
        assert!(prepare_upload("exact.png", &exact).is_ok());
        let over = make_png(100, 100, MAX_IMAGE_DECODED_BYTES + 1);
        assert_eq!(
            prepare_upload("over.png", &over).unwrap_err().error_code,
            Some(DeskErrorCode::AI_UPLOAD_TOO_LARGE.code())
        );

        // Zero or oversized dimensions rejected with AI_UPLOAD_UNSUPPORTED.
        assert_eq!(
            prepare_upload("zero.png", &make_png(0, 10, 64))
                .unwrap_err()
                .error_code,
            Some(DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code())
        );
        assert_eq!(
            prepare_upload("huge.png", &make_png(MAX_IMAGE_DIMENSION + 1, 10, 64))
                .unwrap_err()
                .error_code,
            Some(DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code())
        );
        // Truncated JPEG header rejected.
        assert_eq!(
            prepare_upload("bad.jpg", &[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x02])
                .unwrap_err()
                .error_code,
            Some(DeskErrorCode::AI_UPLOAD_UNSUPPORTED.code())
        );
        // OwnerUpload image verifies cleanly on targetless sessions (device_id == "").
        let envelope = crate::model_message_labels::model_bound_user_message(
            "m-img".into(),
            "see image".into(),
            desk_agent_protocol::data_lineage::DestinationIdentity::Model {
                connection_id: "c1".into(),
                connection_revision: 1,
                model_id: "vision".into(),
                profile_revision: 1,
            },
        )
        .unwrap()
        .data_envelope;
        let rec = attachment_record(
            "img-1",
            "conv",
            "actor",
            "",
            "m-img",
            envelope.as_ref(),
            &parsed_png,
            100,
        )
        .unwrap();
        assert_eq!(rec.metadata.kind, ContentKind::Image);
        assert!(rec.metadata.image_source.is_none());
        assert!(rec.metadata.device_id.is_empty());
    }
}
